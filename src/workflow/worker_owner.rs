//! One detached wfc owns and reaps one Linux worker tree.
use super::{
    controller, ensure_state_writable, messages, read_record, record_scope, valid_id,
    valid_identity, writable_state_dir,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::{
    fs::{FileExt, MetadataExt, OpenOptionsExt},
    process::{CommandExt, ExitStatusExt},
};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub const CLOSE_USAGE: &str = "wfc close DISPATCH [--owner-token TOKEN]";
const POLL: Duration = Duration::from_millis(50);

pub fn command(program: &Path) -> Result<Command> {
    let mut owner = Command::new(std::env::current_exe()?);
    owner.arg("--worker-owner").arg(program);
    new_session(&mut owner);
    Ok(owner)
}

pub(super) fn new_session(command: &mut Command) {
    // SAFETY: setsid is async-signal-safe and touches only the child.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn launch(mut command: Command) -> Result<()> {
    let mut owner = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start detached worker owner")?;
    let mut ready = String::new();
    BufReader::new(owner.stdout.take().unwrap()).read_line(&mut ready)?;
    if ready.trim_end() != "ready" {
        let exit = owner.wait()?;
        bail!(
            "start controlled worker: {} (owner {exit})",
            ready.trim_end()
        );
    }
    Ok(())
}

fn owner_path(dir: &Path, record: &Value) -> Result<PathBuf> {
    let dispatch = record["dispatch"]
        .as_str()
        .filter(|id| valid_id(id))
        .context("invalid dispatch identity")?;
    let attempt = record["attempt"]
        .as_str()
        .filter(|id| valid_identity(id, "a-"))
        .context("invalid attempt identity")?;
    Ok(dir.join(format!("{dispatch}.{attempt}.owner")))
}

// Only an owner holds an exclusive lock. Readers acquire shared locks so a
// finished result is visible in full, including to concurrent close calls.
fn shared_lock(file: &File) -> Result<bool> {
    match file.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

// The first line starts with a one-byte close flag and binds the file to
// this state directory and dispatch/attempt. The second line is the outcome.
fn owner_identity(record: &Value) -> String {
    format!(" {} {} ", record["dispatch"], record["attempt"])
}

fn owner_header(dir: &Path, record: &Value) -> Result<String> {
    let meta = dir.metadata()?;
    Ok(format!(
        "0{}{}:{}\n",
        owner_identity(record),
        meta.dev(),
        meta.ino()
    ))
}

fn open_owner(dir: &Path, record: &Value, writable: bool) -> Result<(File, bool)> {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(owner_path(dir, record)?)
        .context("open worker owner record")?;
    ensure!(file.metadata()?.is_file(), "invalid worker owner file");
    let unlocked = shared_lock(&file)?;
    // Completed results can be read from an archive. A live control file
    // belongs only to its original state directory, even if hard-linked.
    let identity = if unlocked {
        owner_identity(record)
    } else {
        owner_header(dir, record)?[1..].to_owned()
    };
    let mut actual = vec![0; identity.len()];
    file.read_exact_at(&mut actual, 1)?;
    ensure!(
        actual == identity.as_bytes(),
        "worker owner identity mismatch"
    );
    Ok((file, unlocked))
}

fn outcome(file: &File) -> Result<Value> {
    let result = BufReader::new(file)
        .lines()
        .nth(1)
        .transpose()?
        .context("worker owner stopped without a confirmed outcome")?;
    serde_json::from_str(&result).context("invalid worker outcome")
}

fn close_requested(file: &File) -> Result<bool> {
    let mut flag = [0];
    file.read_exact_at(&mut flag, 0)?;
    Ok(&flag == b"1")
}

pub fn status(dir: &Path, record: &Value) -> Result<Value> {
    let (file, unlocked) = open_owner(dir, record, false)?;
    if unlocked {
        return Ok(outcome(&file).unwrap_or_else(|_| json!({"state":"unknown"})));
    }
    Ok(json!({"state":"running"}))
}

// The publisher holds the attempt lock shared with close while reading this flag.
pub(super) fn question_blocked(dir: &Path, record: &Value) -> Result<bool> {
    let (file, unlocked) = open_owner(dir, record, false)?;
    Ok(close_requested(&file)?
        || (unlocked
            && outcome(&file).is_ok_and(|worker| {
                matches!(
                    worker["state"].as_str(),
                    Some("exited" | "cancelled" | "not_started")
                )
            })))
}

pub fn parse_close(args: &[OsString]) -> Result<(&str, Option<&str>)> {
    let mut id = None;
    let [token] = messages::options(args, ["--owner-token"], Some((&mut id, "dispatch ID")))?;
    Ok((id.context("missing dispatch ID")?, token))
}

pub fn close(id: &str, explicit_token: Option<&str>) -> Result<Value> {
    ensure!(valid_id(id), "invalid dispatch ID");
    let state = writable_state_dir()?;
    let dir = state.join("dispatches");
    let record = super::assignment::public_record(&dir, id)?
        .with_context(|| format!("unknown dispatch {id}"))?;
    validate_close(&record)?;
    let scope = record_scope(&record).context("invalid dispatch scope")?;
    let token = controller::token(explicit_token);
    let authorize = || controller::Owners::read(&state)?.require(scope, token.as_deref(), "close");
    let hosted = record["host"].is_string();
    let controlled = record.get("worker").is_some();
    if !authorize()? && super::assignment::unresolved_resume(&record).is_none() {
        // A confirmed archive can be read before taking a write lock. Any
        // inconclusive or failed read goes through the usual locked path.
        let archived = if hosted {
            super::backend::read_only_close(&state, &record)
        } else if controlled {
            open_owner(&dir, &record, false).and_then(|(owner, finished)| {
                if !finished {
                    return Ok(None);
                }
                outcome(&owner)?;
                Ok(Some(raw_close_receipt(&record, true)))
            })
        } else {
            Ok(None)
        };
        if let Ok(Some(receipt)) = archived {
            if !authorize()?
                && super::assignment::public_record(&dir, id)?.as_ref() == Some(&record)
            {
                return Ok(receipt);
            }
        }
    }
    let _request_lock = record["workstationRequest"].as_str()
        .map(|request| super::workstation::request_lock(&state, request)).transpose()?;
    let _scope_lock = controller::lock_scope(&state, scope)?;
    authorize()?;
    let mut record = super::assignment::workstation_record(&dir, id)?.context("dispatch disappeared")?;
    ensure!(record_scope(&record) == Some(scope), "dispatch scope changed before close");
    if record["workstationRequest"].is_string() {
        if let Some(recovered) = super::resume::recover_unstarted_workstation_resume(
            &state, &record, || authorize().map(|_| ()),
        )? {
            record = recovered;
        }
        require_resolved_resume(&record)?;
    }
    let initial = super::workstation::is_initial_attempt(&record);
    if initial
        && (record["createPending"] == true
            || (record["create"]["result"] == "definitely-not-sent" && record["create"]["ticket"].is_null()))
    {
        if let Some(retired) = super::workstation::retire_unsubmitted(&state, &record)? {
            record = retired;
        }
    }
    if initial
        && record["workstation"].is_object()
        && (record["createPending"] == true || record["create"]["result"] == "uncertain")
        && super::workstation::has_launch_intent(&dir, id, &record)?
    {
        if let Ok(Some(receipt)) = crate::bundled::recover_workstation_create(&state, id, &record["attempt"]) {
            if receipt["result"] == "definitely-not-sent" && receipt["cleanup"] == "confirmed" {
                let _ledger = super::messages::lock_for_publish(&state)?;
                authorize()?;
                record = super::workstation::publish_recovered(&dir, id, &record, receipt)?;
            }
        }
    }
    if record["workstation"].is_object() && record["create"]["result"] == "definitely-not-sent"
        && crate::bundled::workstation_unstarted_and_clean(&state, &record["create"]["ticket"]).unwrap_or(false)
    {
        let mut result = raw_close_receipt(&record, true);
        result["worker"] = json!({"state":"not_started","exit_code":null,"signal":null});
        result["workstationReleased"] = json!(super::workstation::release_unstarted(&state, &record)?);
        return Ok(result);
    }
    let mut result = close_locked(&state, &record)?;
    if record["workstation"].is_object()
        && super::workstation::release_unstarted(&state, &record)?
    {
        result["workstationReleased"] = json!(true);
    }
    Ok(result)
}

pub(super) fn validate_close(record: &Value) -> Result<()> {
    super::assignment::require_not_tmux_history(record)?;
    ensure!(record["legacyArchived"] != true, "offline legacy assignment has no close target");
    ensure!(
        record["publicationDiagnostic"].is_null(),
        "close uncertain: {}",
        record["publicationDiagnostic"]
    );
    ensure!(
        record.get("controllerOwner").is_none_or(Value::is_null),
        "controller owner authorization required"
    );
    Ok(())
}

fn raw_close_receipt(record: &Value, already_gone: bool) -> Value {
    let mut receipt = json!({"operation":"close","result":"completed","dispatch":record["dispatch"],
        "round":record["round"],"attempt":record["attempt"]});
    if already_gone {
        receipt["diagnostic"] = json!("session was already gone");
    }
    receipt
}

pub(super) fn require_resolved_resume(record: &Value) -> Result<()> {
    if let Some(event) = super::assignment::unresolved_resume(record) {
        anyhow::bail!(
            "resume audit {} is unresolved; inspect status and reconcile before closing",
            event["id"]
        );
    }
    Ok(())
}

// The caller holds the authorized scope lock for this assignment.
pub(super) fn close_locked(state: &Path, selected: &Value) -> Result<Value> {
    close_with_handoff(state, selected, None)
}

pub(super) fn close_for_handoff_locked(
    state: &Path,
    selected: &Value,
    audit: usize,
) -> Result<Value> {
    close_with_handoff(state, selected, Some(audit))
}

fn close_with_handoff(state: &Path, selected: &Value, handoff: Option<usize>) -> Result<Value> {
    ensure_state_writable(state)?;
    let id = selected["dispatch"].as_str().context("missing dispatch")?;
    let dir = state.join("dispatches");
    let current = super::assignment::public_record(&dir, id)?
        .context("dispatch disappeared while preparing close")?;
    let record = &current;
    ensure!(
        record_scope(record) == record_scope(selected)
            && record["round"] == selected["round"]
            && record["attempt"] == selected["attempt"]
            && record["executionId"] == selected["executionId"],
        "dispatch changed while preparing close; inspect status and retry"
    );
    validate_close(record)?;
    require_resolved_resume(record)?;
    match (handoff, super::assignment::unresolved_handoff(record)) {
        (None, None) => (),
        (Some(id), Some(event))
            if record == selected
                && event["id"] == id
                && event["phase"] == "closing"
                && event["fromAttempt"] == record["attempt"]
                && event["result"] == "pending" =>
        {
            ()
        }
        (_, event) => anyhow::bail!(
            "handoff audit {} is unresolved; inspect status and reconcile before closing",
            event.map_or(&Value::Null, |event| &event["id"])
        ),
    }
    if record["host"].is_string() {
        return super::backend::close(state, record);
    }
    // Older foreground records were only published after successful exit.
    let mut already_gone = true;
    if record.get("worker").is_some() {
        let (reader, unlocked) = open_owner(&dir, record, false)?;
        let _lock;
        let (owner, unlocked) = if unlocked {
            (reader, true)
        } else {
            // A verified finished archive can be replayed read-only. Only
            // a live attempt needs the write lock and a fresh owner check.
            _lock = super::assignment::close_lock(state, record)?;
            let (reader, unlocked) = open_owner(&dir, record, false)?;
            if unlocked {
                (reader, true)
            } else {
                open_owner(&dir, record, true)?
            }
        };
        already_gone = unlocked;
        if !already_gone {
            owner
                .write_all_at(b"1", 0)
                .context("request worker close")?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !shared_lock(&owner)? {
                ensure!(
                    Instant::now() < deadline,
                    "worker close still pending for {id}"
                );
                std::thread::sleep(POLL);
            }
        }
        outcome(&owner)?;
    }
    Ok(raw_close_receipt(record, already_gone))
}

pub fn run(args: &[OsString]) -> Result<()> {
    let result = supervise(args);
    if let Err(err) = &result {
        // Launch errors travel on the private readiness pipe. It may already be
        // closed if the dispatcher exited or this is a later supervision error.
        let _ = writeln!(io::stdout().lock(), "error: {err:#}");
    }
    result
}

fn claim_process_identity() -> Result<File> {
    // /proc lists PIDs in the namespace of its mount. Only pass those PIDs to
    // kill when that namespace is also ours (e.g. inside a container).
    let status = fs::read_to_string("/proc/self/status")?;
    let nspid = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    ensure!(
        nspid.map(str::trim) == Some(std::process::id().to_string().as_str()),
        "worker owner needs procfs mounted for its PID namespace"
    );
    // Orphans, including descendants which create their own sessions, will
    // become direct children of this owner when their parent exits.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1
        || unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR
    {
        return Err(io::Error::last_os_error()).context("configure worker owner");
    }
    // A nested dispatch can be adopted by this subreaper too. Each wfc
    // owner marks its own live process inode before launching any children.
    let process = File::open("/proc/self")?;
    process.lock()?;
    File::open("/proc/thread-self/children").context("read Linux child process identities")?;
    Ok(process)
}

fn require_worker_reservation(record: &Value, attempt: &str) -> Result<()> {
    super::assignment::require_not_tmux_history(record)?;
    ensure!(
        super::assignment::valid_reservation(record) && record["attempt"] == attempt,
        "dispatch identity mismatch"
    );
    ensure!(
        record["round"] == 1
            && record["legacyArchived"] != true
            && ["backend", "host", "create", "executionId"]
                .iter()
                .all(|key| record[*key].is_null())
            && record["worker"] == json!({"state":"running"}),
        "worker owner requires an ordinary command reservation"
    );
    Ok(())
}

fn supervise(args: &[OsString]) -> Result<()> {
    let (program, argv) = args.split_first().context("missing worker program")?;
    let state = writable_state_dir()?;
    let dir = state.join("dispatches");
    let id = std::env::var("WFC_DISPATCH")?;
    ensure!(valid_id(&id), "invalid dispatch ID");
    let pending = dir.join(format!("{id}.pending"));
    let record = read_record(&pending)?;
    require_worker_reservation(&record, &std::env::var("WFC_ATTEMPT")?)?;
    ensure!(
        !dir.join(format!("{id}.json")).try_exists()?,
        "dispatch already published"
    );
    let path = owner_path(&dir, &record)?;
    let _process_identity = claim_process_identity()?;
    let header = owner_header(&dir, &record)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    if let Err(err) = file
        .lock()
        .and_then(|()| file.write_all_at(header.as_bytes(), 0))
    {
        fs::remove_file(path)?;
        return Err(err.into());
    }
    let startup = super::startup::Startup::new(
        &state,
        &id,
        record["attempt"].as_str().context("missing attempt")?,
        None,
    );
    let child = match Command::new(program)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let outcome = json!({"state":"not_started","exit_code":null,"signal":null});
            file.write_all_at(outcome.to_string().as_bytes(), header.len() as u64)?;
            file.sync_data()?;
            fs::rename(&pending, dir.join(format!("{id}.json")))?;
            startup.spawn_failed(err.kind());
            return Err(err).context("spawn worker");
        }
    };
    let watching = startup.watch(&child);
    let root = child.id() as i32;
    let (published, observed_root) = publish_while_observing(root, || {
        fs::rename(&pending, dir.join(format!("{id}.json")))
    });
    if published.is_ok() {
        let _ = writeln!(io::stdout().lock(), "ready");
    }
    let result = watch_tree(
        &file,
        root,
        published.is_err(),
        published.is_ok().then_some(watching),
        observed_root,
    )?;
    if let Err(err) = published {
        fs::remove_file(path)?;
        return Err(err).context("publish dispatch record");
    }
    file.write_all_at(result.to_string().as_bytes(), header.len() as u64)?;
    file.sync_data()?;
    Ok(())
}

fn publish_while_observing(
    root: i32,
    publish: impl FnOnce() -> io::Result<()>,
) -> (io::Result<()>, Option<Instant>) {
    if exit_pending(root).unwrap_or(false) {
        let observed = Instant::now();
        return (publish(), Some(observed));
    }
    let (finished, publishing) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // WNOWAIT leaves the child pinned for the owner, which still reaps
        // and distinguishes natural exit from an actual close signal.
        let observer = std::thread::Builder::new().spawn_scoped(scope, move || loop {
            if exit_pending(root).unwrap_or(false) {
                return Some(Instant::now());
            }
            match publishing.recv_timeout(Duration::from_millis(5)) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                _ => return exit_pending(root).unwrap_or(false).then(Instant::now),
            }
        });
        let published = publish();
        let _ = finished.send(());
        let observed = observer
            .ok()
            .and_then(|thread| thread.join().ok().flatten());
        (published, observed)
    })
}

fn watch_tree(
    file: &File,
    root: i32,
    mut closing: bool,
    mut startup: Option<super::startup::Running<'_>>,
    mut observed_root: Option<Instant>,
) -> Result<Value> {
    let mut root_exit = None;
    let mut killed_root = false;
    'reap: loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL) };
        if pid > 0 {
            if pid == root && root_exit.is_none() {
                let exit = ExitStatus::from_raw(status);
                let observed = observed_root.unwrap_or_else(Instant::now);
                root_exit = Some(exit);
                if let Some(startup) = startup.take() {
                    if !close_killed_root(killed_root, exit) {
                        startup.exited(exit, observed);
                    }
                }
            }
            continue;
        }
        if pid == -1 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ECHILD) {
                break;
            }
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if !closing {
            closing = close_requested(file)?;
        }
        if closing || root_exit.is_some() {
            // Children remain pinned until our next waitpid. An independent
            // wfc owner's process lock protects its entire subtree. Hold our
            // shared lock through kill so a new owner cannot race this check.
            let mut nested = false;
            let mut owned = false;
            let children = fs::read_to_string("/proc/thread-self/children")?;
            for pid in children.split_whitespace() {
                let pid: i32 = pid.parse()?;
                let process = File::open(format!("/proc/{pid}"))?;
                if !shared_lock(&process)?
                    && unsafe { libc::getsid(pid) } == pid
                    && fs::read(format!("/proc/{pid}/cmdline"))?
                        .split(|byte| *byte == 0)
                        .nth(1)
                        == Some(b"--worker-owner")
                {
                    nested = true;
                    continue;
                }
                owned = true;
                if closing {
                    if pid == root && root_exit.is_none() {
                        if killed_root {
                            continue;
                        }
                        if exit_pending(root)? {
                            observed_root.get_or_insert_with(Instant::now);
                            continue 'reap;
                        }
                    }
                    if unsafe { libc::kill(pid, libc::SIGKILL) } == -1 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() != Some(libc::ESRCH) {
                            return Err(err).context("stop owned worker");
                        }
                    } else if pid == root && root_exit.is_none() {
                        killed_root = true;
                    }
                }
            }
            if nested && !owned && root_exit.is_some() {
                break;
            }
        }
        std::thread::sleep(POLL);
    }
    let exit = root_exit.context("missing worker exit status")?;
    let state = if close_killed_root(killed_root, exit) {
        "cancelled"
    } else {
        "exited"
    };
    Ok(json!({"state":state,"exit_code":exit.code(),"signal":exit.signal()}))
}

fn close_killed_root(killed_root: bool, exit: ExitStatus) -> bool {
    killed_root && exit.signal() == Some(libc::SIGKILL)
}

fn exit_pending(pid: i32) -> io::Result<bool> {
    // A successful kill can also target an unreaped zombie. Check for a
    // waitable natural exit before treating this as an active close.
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } == 0
        {
            return Ok(unsafe { info.assume_init().si_pid() } == pid);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_requires_an_ordinary_command_generation() {
        let attempt = "a-123456789abc";
        let row = json!({"dispatch":"d-00000031","attempt":attempt,"round":1,
                         "worker":{"state":"running"}});
        assert!(require_worker_reservation(&row, attempt).is_ok());
        for backend in ["tmux", "herdr", "bundled"] {
            let mut hosted = row.clone();
            hosted["backend"] = json!(backend);
            assert!(require_worker_reservation(&hosted, attempt).is_err());
        }
        let mut legacy = row.clone();
        legacy["host"] = json!("codex");
        assert!(require_worker_reservation(&legacy, attempt).is_err());
        assert!(require_worker_reservation(&row, "a-aaaaaaaaaaaa").is_err());
    }

    #[test]
    fn startup_observes_natural_exit_during_controlled_publication() -> Result<()> {
        let state = std::env::temp_dir().join(format!("wfc-slow-publish-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let dispatch = "d-aabbccdd";
            let attempt = "a-123456789abc";
            let dir = state.join("dispatches");
            fs::create_dir_all(&dir)?;
            let pending = super::super::assignment::reserve(
                &dir,
                dispatch,
                &json!({
                    "dispatch":dispatch,"attempt":attempt,"round":1,"scope":"slow-publication",
                    "role":"fixture","cwd":state,"report":state.join("report"),
                }),
            )?;
            let mut child = Command::new("/bin/sh")
                .args(["-c", "read -r line; exit 17"])
                .stdin(Stdio::piped())
                .spawn()?;
            let pid = child.id();
            let startup = super::super::startup::Startup::new(&state, dispatch, attempt, None);
            let watching = startup.watch(&child);
            let (published, observed) = publish_while_observing(pid as i32, || {
                drop(child.stdin.take());
                std::thread::sleep(Duration::from_millis(350));
                fs::rename(&pending, dir.join(format!("{dispatch}.json")))
            });
            let exit = child.wait()?;
            published?;
            assert_eq!(exit.code(), Some(17));
            watching.exited(
                exit,
                observed.context("exit was not observed during publication")?,
            );
            let history = super::super::messages::history(&state, dispatch)?;
            assert_eq!(history.len(), 1);
            assert_eq!(history[0]["attempt"], attempt);
            assert_eq!(history[0]["scope"], "slow-publication");
            assert_eq!(history[0]["fault"]["exitCode"], 17);
            assert_eq!(history[0]["fault"]["pid"], pid);
            Ok(())
        })();
        let _ = fs::remove_dir_all(state);
        result
    }
}
