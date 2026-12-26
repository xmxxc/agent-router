use super::Outcome;
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, BufRead, BufReader, Read, Seek},
    path::PathBuf,
};
#[cfg(target_os = "linux")]
use std::{
    process::{Command, Stdio},
    time::Duration,
};
use uuid::Uuid;

pub(in crate::workflow) fn codex_home() -> io::Result<PathBuf> {
    let home = || {
        env::home_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing Codex home"))
    };
    let Some(path) = env::var_os("CODEX_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
    else {
        return Ok(home()?.join(".codex"));
    };
    match path.strip_prefix("~") {
        Ok(rest) => Ok(home()?.join(rest)),
        Err(_) => Ok(path),
    }
}

pub(super) struct Controller {
    pub(super) thread: String,
    pub(super) rollout: PathBuf,
}

#[cfg(windows)]
#[derive(Default)]
pub(super) struct QueueActivity(Option<(super::Stamp, bool)>);

#[cfg(windows)]
impl QueueActivity {
    pub(super) fn busy(&mut self, rollout: &std::path::Path) -> Result<bool> {
        let stamp = super::Stamp::at(rollout)?.context("missing Codex rollout")?;
        if let Some((previous, busy)) = self.0 {
            if previous == stamp {
                return Ok(busy);
            }
        }
        let busy = queue_busy(rollout)?;
        self.0 = Some((stamp, busy));
        Ok(busy)
    }
}

// Desktop and managed Codex can expose a queue without a control socket.
// Look for the latest native turn boundary, starting with the end of the
// rollout so a long-running chat doesn't need a full replay on every poll.
#[cfg(windows)]
fn queue_busy(rollout: &std::path::Path) -> Result<bool> {
    let mut file = super::super::open_relay_file(fs::OpenOptions::new().read(true)).open(rollout)?;
    let len = file.metadata()?.len();
    let mut window = 64 * 1024;
    let mut line = Vec::new();
    loop {
        let start = len.saturating_sub(window);
        file.seek(io::SeekFrom::Start(start))?;
        let mut reader = BufReader::new((&file).take(len - start));
        if start > 0 {
            reader.skip_until(b'\n')?;
        }
        let mut busy = None;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            let Ok(text) = std::str::from_utf8(&line) else { continue };
            if !text.contains("\"event_msg\"") {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(text) else { continue };
            if event["type"] == "event_msg" {
                match event["payload"]["type"].as_str() {
                    Some("task_started") => busy = Some(true),
                    Some("task_complete" | "turn_aborted") => busy = Some(false),
                    _ => (),
                }
            }
        }
        if let Some(busy) = busy {
            return Ok(busy);
        }
        if start == 0 {
            // Older producers have no turn events. Keep native queue semantics.
            return Ok(false);
        }
        window = window.saturating_mul(2);
    }
}

// A queue command may have succeeded even though its result was lost and the
// private app-server has no socket. Only a complete native user event with the
// original serialized batch counts. Absence is never evidence of non-delivery.
#[cfg(windows)]
pub(super) fn queue_received(claim: &super::RelayClaim) -> Result<bool> {
    use crate::workflow::messages::body_hash;

    let dest = &claim.destination;
    let rollout = dest.rollout.as_deref().context("missing original Codex rollout")?;
    let file = super::super::open_relay_file(fs::OpenOptions::new().read(true)).open(rollout)?;
    let len = file.metadata()?.len();
    let mut line = Vec::new();
    let mut reader = BufReader::new(file);
    reader.by_ref().take(4 * 1024 * 1024).read_until(b'\n', &mut line)?;
    let meta: Value = serde_json::from_slice(&line).context("missing original session metadata")?;
    ensure!(
        meta["type"] == "session_meta" && meta["payload"]["id"] == dest.target,
        "Codex rollout identity changed"
    );
    // Bound local recovery work. Older or incomplete entries remain eligible
    // for the normal app-server queue and turn-history checks.
    let start = len.saturating_sub(4 * 1024 * 1024);
    if start > reader.stream_position()? {
        reader.seek(io::SeekFrom::Start(start))?;
        reader.skip_until(b'\n')?;
    }
    let mut tail = reader.take(4 * 1024 * 1024);
    loop {
        line.clear();
        if tail.read_until(b'\n', &mut line)? == 0 {
            return Ok(false);
        }
        if !line.ends_with(b"\n")
            || !std::str::from_utf8(&line).is_ok_and(|text| text.contains("\"user_message\""))
        {
            continue;
        }
        if let Ok(event) = serde_json::from_slice::<Value>(&line) {
            let item = &event["payload"];
            if event["type"] == "event_msg" && item["type"] == "user_message"
                && item["message"].as_str().is_some_and(|text| body_hash(text) == claim.payload_hash)
            {
                return Ok(true);
            }
        }
    }
}

pub(super) fn controller(thread: &str) -> Result<Controller> {
    let thread = Uuid::parse_str(thread)
        .context("Codex controller thread must be a session UUID")?
        .to_string();
    if let Ok(current) = env::var("CODEX_THREAD_ID") {
        ensure!(
            current.is_empty() || current.eq_ignore_ascii_case(&thread),
            "Codex thread {thread} differs from CODEX_THREAD_ID={current}"
        );
    }
    let root = codex_home()?.join("sessions");
    let mut dirs = vec![root.clone()];
    let suffix = format!("-{thread}.jsonl");
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !kind.is_file() || !name.starts_with("rollout-") || !name.ends_with(&suffix) {
                continue;
            }
            let Ok(file) =
                super::super::open_relay_file(fs::OpenOptions::new().read(true)).open(entry.path())
            else {
                continue;
            };
            let mut line = Vec::new();
            // Only the first rollout record can identify the controller.
            BufReader::new(file)
                .take(4 * 1024 * 1024)
                .read_until(b'\n', &mut line)?;
            let Ok(meta) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if meta["type"] != "session_meta" || meta["payload"]["id"] != thread {
                continue;
            }
            ensure!(
                meta["payload"]["source"].get("subagent").is_none(),
                "Codex thread {thread} is a sub-agent"
            );
            return Ok(Controller {
                thread,
                rollout: entry.path(),
            });
        }
    }
    bail!(
        "no rollout for Codex thread {thread} under {}",
        root.display()
    )
}

pub(super) fn refusal(
    stdout: &mut fs::File,
    stderr: &mut fs::File,
    thread: &OsStr,
    check_capacity: bool,
) -> io::Result<Option<Outcome>> {
    // Codex 0.171.0 wraps the pre-insert QueueStore capacity error in the
    // thread/queue/add JSON-RPC diagnostic. Match the complete transcript.
    const FULL: &[u8] = concat!(
        "Error: failed to queue session message: thread/queue/add failed: ",
        "queue cannot contain more than 100 submissions (code -32600)\n",
    )
    .as_bytes();
    if check_capacity
        && stdout.metadata()?.len() == 0
        && stderr.metadata()?.len() == FULL.len() as u64
    {
        stderr.rewind()?;
        let mut transcript = [0; FULL.len()];
        stderr.read_exact(&mut transcript)?;
        if transcript == FULL {
            return Ok(Some(Outcome::TargetFull));
        }
    }
    #[cfg(windows)]
    if check_capacity
        && stdout.metadata()?.len() == 0
        && stderr.metadata()?.len() == FULL.len() as u64 + 1
    {
        stderr.rewind()?;
        let mut transcript = vec![0; FULL.len() + 1];
        stderr.read_exact(&mut transcript)?;
        if transcript.ends_with(b"\r\n") && transcript[..FULL.len() - 1] == FULL[..FULL.len() - 1] {
            return Ok(Some(Outcome::TargetFull));
        }
    }
    let Some(stdout_refused) = missing_rollout(stdout, thread)? else {
        return Ok(None);
    };
    Ok(missing_rollout(stderr, thread)?
        .is_some_and(|stderr_refused| stdout_refused || stderr_refused)
        .then_some(Outcome::Missing))
}

// None means unrelated output. Some(false) means the stream is whitespace only.
fn missing_rollout(output: &mut fs::File, thread: &OsStr) -> io::Result<Option<bool>> {
    output.rewind()?;
    let length = output.metadata()?.len();
    let mut lines = BufReader::new(output.take(length));
    let mut prefix = Vec::new();
    let mut refused = false;
    loop {
        prefix.clear();
        let n = lines.by_ref().take(512).read_until(b'\n', &mut prefix)?;
        if n == 0 {
            return Ok(Some(refused));
        }
        if prefix.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if n == 512 && prefix.last() != Some(&b'\n') {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&prefix);
        let mut diagnostic = line.trim();
        while let Some(rest) = ["Error: ", "error: ", "codex queue: "]
            .iter()
            .find_map(|prefix| diagnostic.strip_prefix(prefix))
        {
            diagnostic = rest;
        }
        const MISSING: &str = "no rollout found for thread";
        if diagnostic == MISSING {
            refused = true;
            continue;
        }
        if let Some(id) = diagnostic
            .strip_prefix(MISSING)
            .and_then(|rest| rest.strip_prefix(' '))
        {
            let id = id.strip_prefix("id ").unwrap_or(id);
            if id.eq_ignore_ascii_case(&thread.to_string_lossy()) {
                refused = true;
                continue;
            }
        }
        // A historical refusal can occur before or after evidence of submission.
        // Only a complete transcript consisting of explicit refusals is conclusive.
        return Ok(None);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn queue(
    thread: &str,
    messages: &[Value],
    text: &str,
    limit: Duration,
    scope_lock: Option<&std::fs::File>,
    target_lock: &std::fs::File,
) -> Result<Outcome> {
    let ids: Vec<_> = messages.iter().map(|m| m["id"].as_u64().unwrap()).collect();
    let mut supervisor = Command::new(env::current_exe()?);
    crate::workflow::controller::strip_credentials(&mut supervisor);
    supervisor
        .arg("--relay-queue")
        .arg(std::process::id().to_string())
        .arg(limit.as_secs_f64().to_string())
        .arg(thread)
        .arg(text);
    // The supervisor holds both locks through queue cleanup and recording a
    // cooldown, even if the relay dies. The Codex child replaces both fds.
    let locks = scope_lock
        .map(fs::File::try_clone)
        .transpose()
        .and_then(|scope| target_lock.try_clone().map(|target| (scope, target)));
    let (scope_lock, target_lock) = match locks {
        Ok(locks) => locks,
        Err(e) => {
            println!(
                "router relay: queue supervisor could not inherit locks for messages {ids:?}: {e}"
            );
            return Ok(Outcome::Failed);
        }
    };
    supervisor
        .stdin(scope_lock.map_or_else(Stdio::null, Stdio::from))
        .stdout(Stdio::from(target_lock));
    crate::workflow::worker_owner::new_session(&mut supervisor);
    let mut child = match supervisor.spawn() {
        Ok(child) => child,
        Err(e) if e.raw_os_error() == Some(libc::E2BIG) => return Ok(Outcome::TooLong),
        Err(e) => {
            println!("router relay: queue supervisor could not start for messages {ids:?}: {e}");
            return Ok(Outcome::Failed);
        }
    };
    let outcome = match child.wait()?.code() {
        Some(0) => Outcome::Delivered,
        Some(code) if code == Outcome::Failed as i32 => Outcome::Failed,
        Some(code) if code == Outcome::TooLong as i32 => Outcome::TooLong,
        Some(code) if code == Outcome::Missing as i32 => Outcome::Missing,
        Some(code) if code == Outcome::TargetFull as i32 => Outcome::TargetFull,
        _ => {
            println!("router relay: delivery of messages {ids:?} is uncertain");
            Outcome::Uncertain
        }
    };
    Ok(outcome)
}

#[cfg(windows)]
pub(super) use super::windows_queue::queue;
