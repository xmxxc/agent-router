//! Persist the claim before crossing the transport boundary. Only the exact
//! still-outstanding claim can be settled when the transport returns.
mod codex;
mod codex_backoff;
#[cfg(target_os = "linux")]
mod opencode;
#[cfg(target_os = "linux")]
pub(crate) mod queue_owner;
#[cfg(windows)]
mod windows_queue;
#[cfg(windows)]
pub(crate) use windows_queue::run as run_windows_queue;
mod registration;
pub use registration::waiters;

use super::{
    generations::{GenerationStamps, Generations, Stamp},
    message_boundary, spaced_json, Identity, Inbox, State,
};
use crate::workflow::{
    assignment::MessageBoundary, controller, ensure_state_writable, writable_state_dir,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    ffi::OsString,
    fs::{self, File, TryLockError},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use {super::recovery::Scan, crate::workflow::worker_owner, std::os::unix::fs::OpenOptionsExt};

#[cfg(target_os = "linux")]
pub const USAGE: &str = "wfc relay (--codex | --codex-thread UUID | --opencode-url URL --opencode-session ID) [--scope NAME] [--for SECONDS] [--detach] [--stall-after SECONDS] [--owner-token TOKEN]";
#[cfg(windows)]
pub const USAGE: &str = "wfc relay (--codex | --codex-thread UUID) [--scope NAME] [--for SECONDS] [--detach] [--owner-token TOKEN]";

pub struct Relay<'a> {
    scope: Option<&'a str>,
    target: Target<'a, Option<&'a str>>,
    detach: bool,
    lifetime: Option<Duration>,
    #[cfg(target_os = "linux")]
    stall: Option<Duration>,
    owner_token: Option<&'a str>,
}

#[cfg(target_os = "linux")]
enum Target<'a, Thread> {
    Codex(Thread),
    OpenCode(opencode::Target<'a>),
}

#[cfg(windows)]
enum CodexTarget<Thread> {
    Codex(Thread),
}

#[cfg(windows)]
type Target<'a, Thread> = CodexTarget<Thread>;

impl<'a> Target<'a, Option<&'a str>> {
    fn resolve(self) -> Result<Target<'a, String>> {
        Ok(match self {
            Target::Codex(thread) => {
                let current = env::var("CODEX_THREAD_ID").ok();
                Target::Codex(codex::controller(
                    thread
                        .or(current.as_deref())
                        .filter(|s| !s.is_empty())
                        .context("--codex needs CODEX_THREAD_ID")?,
                )?)
            }
            #[cfg(target_os = "linux")]
            Target::OpenCode(target) => Target::OpenCode(target),
        })
    }
}

fn seconds(value: &str) -> Result<Duration> {
    let seconds: f64 = value.parse()?;
    let duration =
        Duration::try_from_secs_f64(seconds).context("expected finite nonnegative seconds")?;
    // Exact zero means continuous for --for, including after a detached re-exec.
    Ok(if seconds > 0.0 {
        duration.max(Duration::from_nanos(1))
    } else {
        duration
    })
}

impl<'a> Relay<'a> {
    pub fn parse(args: &'a [OsString]) -> Result<Self> {
        let mut codex = false;
        let mut detach = false;
        let mut opts = std::collections::BTreeMap::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let flag = arg.to_str().context("invalid relay option")?;
            match flag {
                "--codex" if !codex => codex = true,
                "--detach" if !detach => detach = true,
                "--codex-thread" | "--opencode-url" | "--opencode-session" | "--scope"
                | "--for" | "--stall-after" | "--owner-token" => {
                    #[cfg(windows)]
                    ensure!(
                        !matches!(
                            flag,
                            "--opencode-url" | "--opencode-session" | "--stall-after"
                        ),
                        "unsupported Windows relay option {flag}"
                    );
                    let v = args
                        .next()
                        .and_then(|v| v.to_str())
                        .filter(|v| {
                            (!v.is_empty() || flag == "--owner-token") && !v.starts_with("--")
                        })
                        .context("missing relay option value")?;
                    ensure!(opts.insert(flag, v).is_none(), "duplicate {flag}");
                }
                _ => bail!("unknown or duplicate relay option {flag}"),
            }
        }
        let thread = opts.get("--codex-thread").copied();
        let url = opts.get("--opencode-url").copied();
        let session = opts.get("--opencode-session").copied();
        let target = match (codex, thread, url, session) {
            (true, None, None, None) | (false, Some(_), None, None) => Target::Codex(thread),
            #[cfg(target_os = "linux")]
            (false, None, Some(url), Some(session)) => Target::OpenCode(opencode::Target::parse(url, session)?),
            _ => bail!("give exactly one controller: --codex, --codex-thread, or --opencode-url with --opencode-session"),
        };
        Ok(Self {
            scope: opts.get("--scope").copied(),
            target,
            detach,
            #[cfg(target_os = "linux")]
            stall: opts.get("--stall-after").map(|v| seconds(v)).transpose()?,
            lifetime: opts
                .get("--for")
                .map(|v| seconds(v))
                .transpose()?
                .filter(|d| !d.is_zero()),
            owner_token: opts.get("--owner-token").copied(),
        })
    }

    pub fn run(self) -> Result<()> {
        self.run_inner(
            #[cfg(windows)]
            false,
        )
    }

    fn run_inner(self, #[cfg(windows)] detached: bool) -> Result<()> {
        let state = writable_state_dir()?;
        let token = controller::token(self.owner_token);
        let preflight = || {
            ensure_state_writable(&state)?;
            controller::Owners::read(&state)?.preflight(self.scope, token.as_deref(), "relay")
        };
        preflight()?;
        let target = self.target.resolve()?;
        let destination = match &target {
            Target::Codex(thread) => ("thread", thread.as_str()),
            #[cfg(target_os = "linux")]
            Target::OpenCode(target) => ("session", target.session),
        };
        let timeout = seconds(&env::var("WFC_QUEUE_TIMEOUT").unwrap_or_else(|_| "60".into()))?;
        // Legacy authorization is scope-wide. Complete it outside all
        // transport locks before starting the delivery window.
        let mut assignments = scope_assignments(&state, self.scope, None, || false)?
            .context("initial relay authorization did not finish")?;
        ensure_state_writable(&state)?;
        if self.detach {
            fs::create_dir_all(&state)?;
            let log = state.join("relay.log");
            let mut options = fs::OpenOptions::new();
            options.append(true).create(true);
            #[cfg(target_os = "linux")]
            options.mode(0o600);
            let out = super::open_relay_file(&mut options).open(&log)?;
            ensure!(out.metadata()?.is_file(), "invalid relay log");
            let mut cmd = Command::new(env::current_exe()?);
            #[cfg(target_os = "linux")]
            cmd.arg("relay");
            #[cfg(windows)]
            cmd.arg("--windows-detached-relay");
            match &target {
                Target::Codex(thread) => cmd.args(["--codex-thread", thread]),
                #[cfg(target_os = "linux")]
                Target::OpenCode(target) => cmd.args([
                    "--opencode-url",
                    target.url,
                    "--opencode-session",
                    target.session,
                ]),
            };
            if let Some(scope) = self.scope {
                cmd.args(["--scope", scope]);
            }
            if let Some(limit) = self.lifetime {
                cmd.args(["--for", &limit.as_secs_f64().to_string()]);
            }
            #[cfg(target_os = "linux")]
            if let Some(stall) = self.stall {
                cmd.args(["--stall-after", &stall.as_secs_f64().to_string()]);
            }
            if let Some(token) = &token {
                cmd.env("WFC_CONTROLLER_TOKEN", token)
                    .env_remove("WFC_OWNER_TOKEN");
            }
            let stdout = out.try_clone()?;
            #[cfg(windows)]
            let mut diagnostic_log = out.try_clone().ok();
            cmd.env("WFC_STATE", &state).stdout(stdout).stderr(out);
            #[cfg(target_os = "linux")]
            {
                worker_owner::new_session(&mut cmd);
                let child = cmd.stdin(Stdio::null()).spawn()?;
                println!("{}", json!({"pid":child.id(),"log":log}));
            }
            #[cfg(windows)]
            {
                let mut evidence = None;
                let started =
                    crate::windows_process::background(cmd.stdin(Stdio::piped()), &mut evidence);
                with_detached_stage(started, evidence, diagnostic_log.as_mut(), |child| {
                    start_detached(child, &state, &log, self.scope, destination)
                })?;
            }
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        let _entry = registration::Registration::create(&state, self.scope, destination)?;
        #[cfg(windows)]
        let _entry = {
            let entry = registration::Registration::create(&state, self.scope, destination, detached)?;
            if detached {
                use std::io::Read;
                let mut grant = [0];
                std::io::stdin().read_exact(&mut grant).context("read detached relay startup grant")?;
                ensure!(grant == *b"1", "invalid relay startup grant");
            }
            entry
        };
        let start = Instant::now();
        let remaining = || {
            self.lifetime
                .map_or(Duration::MAX, |d| d.saturating_sub(start.elapsed()))
        };
        let mut budget = match &target {
            #[cfg(target_os = "linux")]
            Target::Codex(_) => {
                let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
                ensure!(page_size > 0, "cannot determine queue argument limit");
                // Linux MAX_ARG_STRLEN counts the terminating NUL.
                page_size as usize * 32
            }
            #[cfg(windows)]
            Target::Codex(_) => 32_000,
            #[cfg(target_os = "linux")]
            Target::OpenCode(_) => usize::MAX, // The batch is an HTTP body, not an argument.
        };
        let mut diagnosed = HashSet::new();
        let backoff = match &target {
            Target::Codex(thread) => Some(codex_backoff::Backoff::new(&state, thread)?),
            #[cfg(target_os = "linux")]
            Target::OpenCode(_) => None,
        };
        #[cfg(target_os = "linux")]
        let mut scan = Scan::default();
        #[cfg(target_os = "linux")]
        let mut watch = super::runtime_fault::Watch::default();
        #[cfg(target_os = "linux")]
        let (max_turn, stall) = (
            crate::workflow::runtime_fault::max_turn(),
            self.stall
                .unwrap_or_else(crate::workflow::runtime_fault::stall_after),
        );
        #[cfg(target_os = "linux")]
        let (mut observations, mut recovery) = (Vec::new(), Vec::new());
        let mut first = true;
        while !remaining().is_zero() {
            preflight()?;
            let was_first = std::mem::replace(&mut first, false);
            if !was_first {
                #[cfg(target_os = "linux")]
                if recovery.is_empty() {
                    recovery = scan.batch(&state, None, self.scope, remaining());
                }
                #[cfg(target_os = "linux")]
                if observations.is_empty() {
                    observations = watch.poll(&state, None, self.scope, remaining());
                }
                let Some(current) =
                    scope_assignments(&state, self.scope, Some(assignments), || {
                        remaining().is_zero()
                    })?
                else {
                    break;
                };
                assignments = current;
            }
            if remaining().is_zero() {
                break;
            }
            let order = transport_lock(&state, self.scope)?;
            let target_lock = match (&backoff, &order) {
                (Some(backoff), Some(_)) => backoff.try_ready()?,
                _ => None,
            };
            let batch = match &order {
                Some(_)
                    if assignments.current_before_claim(&state, || remaining().is_zero())? =>
                {
                    match Inbox::try_open(&state)? {
                        Some(mut inbox) if assignments.namespace_current(&state)? => {
                            preflight()?;
                            #[cfg(target_os = "linux")]
                            if self.scope.is_some() || !assignments.restricted {
                                inbox.recover_startups(&mut scan, std::mem::take(&mut recovery))?;
                                inbox.publish_runtime(
                                    std::mem::take(&mut observations),
                                    max_turn,
                                    stall,
                                )?;
                            } else {
                                recovery.clear();
                                observations.clear();
                            }
                            if backoff.is_some() && target_lock.is_none() {
                                None
                            } else {
                                claim_batch(
                                    &mut inbox,
                                    self.scope,
                                    &assignments,
                                    budget,
                                    &mut diagnosed,
                                )?
                            }
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some((batch, text)) = batch {
                ensure_state_writable(&state)?;
                let limit = remaining().min(timeout);
                let outcome = match &target {
                    Target::Codex(thread) => {
                        let scope_lock = order
                            .as_ref()
                            .and_then(|(_, scope_lock)| scope_lock.as_ref());
                        codex::queue(
                            thread,
                            &batch,
                            &text,
                            limit,
                            scope_lock,
                            target_lock.as_ref().expect("Codex claim holds target lock"),
                        )?
                    }
                    #[cfg(target_os = "linux")]
                    Target::OpenCode(target) => target.deliver(&text, limit),
                };
                // A full target pauses new claims. This batch already has
                // unknown receipts and remains available for explicit resolution.
                if !matches!(outcome, Outcome::Uncertain | Outcome::TargetFull) {
                    loop {
                        if let Some(mut inbox) = Inbox::try_open(&state)? {
                            settle(&mut inbox, &batch, outcome == Outcome::Delivered)?;
                            break;
                        }
                        ensure!(
                            !remaining().is_zero(),
                            "timeout settling queue result; claim remains unknown"
                        );
                        std::thread::sleep(remaining().min(Duration::from_millis(10)));
                    }
                }
                if let Some(thread) = match &target {
                    Target::Codex(thread) => Some(thread),
                    #[cfg(target_os = "linux")]
                    Target::OpenCode(_) => None,
                } {
                    ensure!(
                        outcome != Outcome::Missing,
                        "no rollout found for thread {thread}; messages stay waiting"
                    );
                }
                if outcome == Outcome::TooLong {
                    // exec rejected this exact argument before submission. Its byte
                    // length excludes the NUL, so the next claim must be smaller.
                    budget = argument_size(&text);
                }
                if matches!(outcome, Outcome::Delivered | Outcome::TooLong) {
                    continue;
                }
            } else if was_first || {
                #[cfg(target_os = "linux")]
                {
                    recovery.is_empty() && scan.in_progress()
                }
                #[cfg(windows)]
                {
                    false
                }
            } {
                // Advance an idle recovery scan promptly. A transport attempt
                // that reaches the retry path still waits below.
                continue;
            }
            drop(target_lock);
            drop(order);
            std::thread::sleep(remaining().min(Duration::from_millis(500)));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn run_detached(args: &[OsString]) -> Result<()> {
    use std::io::Read;
    let mut stage = [0];
    std::io::stdin().read_exact(&mut stage).context("read detached relay staging grant")?;
    ensure!(stage == *b"0", "invalid detached relay staging grant");
    controller::require_controller("relay")?;
    let relay = Relay::parse(args)?;
    ensure!(!relay.detach, "detached relay cannot detach again");
    relay.run_inner(true)
}

#[cfg(windows)]
fn start_detached(
    mut child: std::process::Child,
    state: &Path,
    log: &Path,
    scope: Option<&str>,
    destination: (&str, &str),
) -> Result<()> {
    use crate::windows_process as process;
    use std::{io::Write, os::windows::io::AsRawHandle};

    let result = (|| {
        let identity = process::identity(child.id(), child.as_raw_handle())?;
        let mut grant = child.stdin.take().context("missing relay startup pipe")?;
        // The child can register only after its detachment has been verified.
        grant.write_all(b"0").context("stage detached relay registration")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            ensure!(child.try_wait()?.is_none() && Instant::now() < deadline,
                "could not confirm detached relay registration; inspect {}", log.display());
            if registration::staged(state, &identity, scope, destination)? {
                break;
            }
            std::thread::sleep(process::TICK);
        }
        let receipt = json!({"pid":child.id(),"process":identity,"log":log});
        let mut output = std::io::stdout().lock();
        writeln!(output, "{receipt}").context("write detached relay receipt")?;
        output.flush().context("flush detached relay receipt")?;
        // The child starts its delivery window only after the parent's last fallible step.
        grant.write_all(b"1").context("grant detached relay delivery")
    })();
    if result.is_err() {
        drop(child.stdin.take());
        if !matches!(process::wait_for_exit(child.as_raw_handle(), 250), Ok(Some(_))) {
            process::stop_staged(&mut child)?;
        }
    }
    result
}

#[cfg(windows)]
fn with_detached_stage<T>(
    started: Result<T>,
    evidence: Option<crate::windows_process::StageFailure>,
    log: Option<impl std::io::Write>,
    activate: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    if let (Err(_), Some(evidence), Some(mut log)) = (&started, evidence, log) {
        let line = format!("windows-job-startup role=relay {evidence}\n");
        let _ = log.write_all(line.as_bytes());
    }
    activate(started?)
}

// Serialize queue submissions that can overlap, without holding the inbox lock
// across an external call. Scoped senders still progress on independent scopes.
fn transport_lock(state: &Path, scope: Option<&str>) -> Result<Option<(File, Option<File>)>> {
    let mut options = super::private_file();
    options.create(true);
    #[cfg(target_os = "linux")]
    options.custom_flags(libc::O_NOFOLLOW);
    #[cfg(windows)]
    super::open_relay_file(&mut options);
    let transport = options.open(state.join("relay-transport.lock"))?;
    ensure!(
        transport.metadata()?.is_file(),
        "invalid relay transport lock"
    );
    match if scope.is_some() {
        transport.try_lock_shared()
    } else {
        transport.try_lock()
    } {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    if let Some(scope) = scope {
        return Ok(controller::try_scope_lock(state, scope)?.map(|lock| (transport, Some(lock))));
    }
    Ok(Some((transport, None)))
}

// Match the Python queue text, including UTF-8, JSON separators and field order.
const PREFIX: &str = "[router] Messages for the controller: {\"messages\": [";
const SUFFIX: &str = "]}";

fn envelope(m: &Value) -> String {
    let header = [
        "id",
        "messageId",
        "dispatch",
        "type",
        "state",
        "statusVersion",
    ];
    let mut fields = Vec::new();
    let mut field = |k: &str, v: &Value| fields.push(format!("{}: {}", json!(k), spaced_json(v)));
    for k in header {
        field(k, &m[k]);
    }
    for (k, v) in m.as_object().expect("controller message").iter() {
        if !header.contains(&k.as_str()) {
            field(k, v);
        }
    }
    field("delivery", &json!("pending"));
    field(
        "deliveryAttempt",
        &json!(format!(
            "relay:{}:{}",
            m["messageId"].as_str().unwrap(),
            m["statusVersion"]
        )),
    );
    format!("{{{}}}", fields.join(", "))
}

// Discriminants also serve as private exit codes for the Codex queue supervisor.
#[derive(PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Outcome {
    Delivered = 0,
    Failed = 20,
    Missing = 21,
    Uncertain = 22,
    TooLong = 23,
    TargetFull = 24,
}

fn claim_batch(
    inbox: &mut Inbox,
    scope: Option<&str>,
    assignments: &ScopeAssignments,
    budget: usize,
    diagnosed: &mut HashSet<u64>,
) -> Result<Option<(Vec<Value>, String)>> {
    let mut messages = Vec::new();
    let mut text = String::from(PREFIX);
    let dispatches = inbox.dir.join("dispatches");
    for m in &mut inbox.messages {
        if !m.claimable() || scope.is_some_and(|s| s != m.worker.scope()) {
            continue;
        }
        if !assignments.permits(&dispatches, &m.worker) {
            continue;
        }
        let view = m.view_at(State::Unknown, m.delivery.next_version()?);
        let envelope = envelope(&view);
        let size = argument_size(PREFIX) + argument_size(&envelope) + argument_size(SUFFIX) + 1;
        if size > budget {
            if diagnosed.insert(m.id) {
                println!("router relay: message {} ({}) needs {size} queue argument bytes, limit {budget}; available to wait", m.id, m.message_id);
            }
            continue;
        }
        if !messages.is_empty() {
            if argument_size(&text) + 2 + argument_size(&envelope) + argument_size(SUFFIX) + 1
                > budget
            {
                break;
            }
            text.push_str(", ");
        }
        text.push_str(&envelope);
        m.claim(State::Unknown)?;
        messages.push(view);
    }
    if messages.is_empty() {
        return Ok(None);
    }
    text.push_str(SUFFIX);
    inbox
        .save()
        .context("claim controller messages for relay")?;
    Ok(Some((messages, text)))
}

#[cfg(target_os = "linux")]
fn argument_size(text: &str) -> usize {
    text.len()
}

#[cfg(windows)]
fn argument_size(text: &str) -> usize {
    // The complete CreateProcess command line is limited to 32767 UTF-16
    // units. Count quotes and backslashes with their worst-case expansion.
    text.encode_utf16().count() + text.bytes().filter(|b| matches!(b, b'"' | b'\\')).count()
}

struct AssignmentProof {
    stamps: Option<GenerationStamps>,
    identity: Option<(String, u64)>,
    damaged: bool,
    boundary: MessageBoundary,
}

struct ScopeAssignments {
    directory: Option<Stamp>,
    proofs: HashMap<String, AssignmentProof>,
    restricted: bool,
}

impl ScopeAssignments {
    fn namespace_current(&self, state: &Path) -> Result<bool> {
        let dir = state.join("dispatches");
        #[cfg(windows)]
        if !crate::workflow::assignment::ids(&dir)?.iter().eq(self
            .proofs
            .keys()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter())
        {
            return Ok(false);
        }
        Ok(Stamp::at(&dir)? == self.directory)
    }

    // Called after taking transport and scope locks and before taking the
    // inbox lock. Check the whole proof, including records with no messages.
    fn current_before_claim(&self, state: &Path, expired: impl Fn() -> bool) -> Result<bool> {
        let dir = state.join("dispatches");
        if !self.namespace_current(state)? {
            return Ok(false);
        }
        for (id, proof) in &self.proofs {
            if expired() || !proof.stamps.is_some_and(|stamps| stamps.current(&dir, id)) {
                return Ok(false);
            }
        }
        self.namespace_current(state)
    }

    fn permits(&self, dir: &Path, worker: &Identity) -> bool {
        if let Some(proof) = self.proofs.get(&worker.dispatch) {
            if worker.refusal(&proof.boundary).is_some()
                || proof.damaged
                || !proof
                    .stamps
                    .is_some_and(|stamps| stamps.current(dir, &worker.dispatch))
            {
                return false;
            }
            return !self.restricted
                || proof.identity.as_ref().is_some_and(|(attempt, round)| {
                    attempt == &worker.attempt && *round == worker.round
                });
        }
        !self.restricted
    }
}

// A truncated reservation leaves the global relay without trustworthy
// ownership. Scoped relays can still use independently verified assignments.
fn scope_assignments(
    state: &Path,
    scope: Option<&str>,
    previous: Option<ScopeAssignments>,
    expired: impl Fn() -> bool,
) -> Result<Option<ScopeAssignments>> {
    let dir = state.join("dispatches");
    let directory = Stamp::at(&dir)?;
    let mut old = previous.unwrap_or_else(|| ScopeAssignments {
        directory: None,
        proofs: HashMap::new(),
        restricted: false,
    });
    // The directory stamp only tracks the namespace. Recheck each pair's
    // stamps before reusing its parsed metadata, including damaged entries.
    let ids = if cfg!(target_os = "linux") && old.directory == directory {
        old.proofs.keys().cloned().collect()
    } else {
        crate::workflow::assignment::ids(&dir)?
    };
    let mut result = ScopeAssignments {
        directory,
        proofs: HashMap::new(),
        restricted: false,
    };
    for id in ids {
        if expired() {
            return Ok(None);
        }
        let stamps = GenerationStamps::at(&dir, &id).ok();
        let cached = old
            .proofs
            .remove(&id)
            .filter(|proof| stamps.is_some() && proof.stamps == stamps);
        let proof = match cached {
            Some(proof) => proof,
            None => {
                let generations = Generations::read(&dir, &id);
                let boundary = generations.message_boundary();
                for row in generations.rows() {
                    if !crate::workflow::assignment::tmux_history(row)
                        && !row["controllerOwner"].is_null()
                    {
                        let owned = if row["scope"].is_null() {
                            Some(id.as_str())
                        } else {
                            row["scope"].as_str()
                        };
                        ensure!(
                            scope.is_some() && owned.is_some() && scope != owned,
                            "controller owner authorization required for relay"
                        );
                    }
                }
                let unchanged = stamps.is_some_and(|stamps| {
                    stamps == generations.stamps() && stamps.current(&dir, &id)
                });
                let identity = generations.assigned().and_then(|row| {
                    let assigned = if row["scope"].is_null() {
                        Some(id.as_str())
                    } else {
                        row["scope"].as_str()
                    };
                    if scope.is_none() || scope != assigned || !row["controllerOwner"].is_null() {
                        return None;
                    }
                    row["attempt"]
                        .as_str()
                        .zip(row["round"].as_u64())
                        .filter(|(attempt, round)| {
                            crate::workflow::valid_identity(attempt, "a-") && *round > 0
                        })
                        .map(|(attempt, round)| (attempt.to_owned(), round))
                });
                AssignmentProof {
                    stamps: stamps.filter(|_| unchanged),
                    identity,
                    damaged: !unchanged || generations.damaged,
                    boundary,
                }
            }
        };
        result.restricted |= proof.damaged;
        result.proofs.insert(id, proof);
    }
    Ok(Some(result))
}

fn settle(inbox: &mut Inbox, batch: &[Value], received: bool) -> Result<()> {
    let dir = inbox.dir.join("dispatches");
    let mut boundaries = HashMap::new();
    let mut changed = false;
    for (m, claim) in inbox.messages.iter_mut().filter_map(|m| {
        batch
            .binary_search_by_key(&m.id, |v| v["id"].as_u64().unwrap())
            .ok()
            .map(|i| (m, &batch[i]))
    }) {
        if m.delivery.state == State::Unknown
            && claim["statusVersion"] == m.delivery.status_version
            && claim["messageId"] == m.message_id
            && claim["dispatch"] == m.worker.dispatch
        {
            let boundary = boundaries
                .entry(m.worker.dispatch.clone())
                .or_insert_with(|| message_boundary(&dir, &m.worker.dispatch));
            if m.worker.refusal(boundary).is_some() {
                continue;
            }
            m.advance_delivery(if received {
                State::Received
            } else {
                State::Unsent
            })?;
            changed = true;
        }
    }
    if changed {
        inbox.save()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn detached_staging_diagnostic_preserves_the_cli_error() {
        use crate::windows_process::tests::rejected_staging;
        use std::process::{ExitCode, Termination};

        // The exact stderr consumed by the Windows product fixture's exit-69 branch.
        const STDERR: &[u8] = b"Error: enclosing Windows Job prevents detachment\n\nCaused by:\n    permission denied\n";
        const CHILD: &str = "WFC_TEST_RELAY_STAGE_TERMINATION";
        let blocked = |()| panic!("a failed stage must never register a relay or grant delivery");
        if let Some(case) = env::var_os(CHILD) {
            let code = if case == "enclosed" {
                let (error, evidence) = rejected_staging(Ok(true), true);
                with_detached_stage(Err(error), Some(evidence), Some(Vec::new()), blocked).report()
            } else {
                with_detached_stage(Ok(()), None, Some(Vec::new()), Ok).report()
            };
            if code == ExitCode::SUCCESS {
                std::process::exit(0);
            }
            assert_eq!(code, ExitCode::FAILURE);
            std::process::exit(1);
        }
        let run = |case| {
            Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!(
                        "{}::detached_staging_diagnostic_preserves_the_cli_error",
                        module_path!().split_once("::").unwrap().1
                    ),
                    "--nocapture",
                ])
                .env(CHILD, case)
                .output()
                .unwrap()
        };
        let success = run("outside");
        let failure = run("enclosed");
        assert_eq!(success.status.code(), Some(0));
        assert_eq!(failure.status.code(), Some(1));
        assert!(success.stderr.is_empty());
        assert_eq!(failure.stderr, STDERR);
        assert_eq!(failure.stdout, success.stdout); // Only the test harness writes stdout.

        let (error, evidence) = rejected_staging(Ok(true), true);
        let mut log = Vec::new();
        let result = with_detached_stage(Err(error), Some(evidence), Some(&mut log), blocked);
        assert_eq!(
            format!("Error: {:?}\n", result.unwrap_err()).as_bytes(),
            STDERR
        );
        let line = std::str::from_utf8(&log).unwrap();
        assert!(line.ends_with('\n') && line.lines().count() == 1 && line.len() < 1024);
        let evidence: Value = serde_json::from_str(
            line.strip_prefix("windows-job-startup role=relay ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(evidence["child"]["IsProcessInJob"], "in");
        assert_eq!(evidence["cleanup"]["result"], "confirmed");

        struct BrokenLog;
        impl std::io::Write for BrokenLog {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("log path and token must not escape"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                unreachable!()
            }
        }

        for log in [None, Some(BrokenLog)] {
            let (error, evidence) = rejected_staging(Ok(true), true);
            let result = with_detached_stage(Err(error), Some(evidence), log, blocked);
            assert_eq!(
                format!("Error: {:?}\n", result.unwrap_err()).as_bytes(),
                STDERR
            );
        }

        let (error, evidence) = rejected_staging(
            Err(std::io::Error::other("argv/path TOKEN queue data")),
            true,
        );
        let mut log = Vec::new();
        let result = with_detached_stage(Err(error), Some(evidence), Some(&mut log), blocked);
        assert!(format!("{:?}", result.unwrap_err()).contains("argv/path TOKEN queue data"));
        let line = std::str::from_utf8(&log).unwrap();
        for secret in ["argv/path", "TOKEN", "queue data"] {
            assert!(!line.contains(secret));
        }
    }

    #[test]
    fn relay_claim_leaves_retired_attempt_receipts_untouched() -> Result<()> {
        let state = env::temp_dir().join(format!("wfc-relay-history-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let dispatch = "d-00000031";
            let previous = "a-000000000031";
            let current = "a-000000000032";
            let launch = "1".repeat(32);
            let dir = state.join("dispatches");
            fs::create_dir_all(&dir)?;
            let assignment = json!({"dispatch":dispatch,"round":1,"attempt":current,
                "host":"codex","role":"fixture","scope":dispatch,"backend":"herdr",
                "audit":[{"operation":"handoff","dispatch":dispatch,"fromBackend":"tmux",
                          "fromRound":1,"fromAttempt":previous,"round":1,
                          "attempt":current,"toAttempt":current,"target":{"backend":"herdr"},
                          "phase":"complete","result":"accepted","oldWriterStopped":true,
                          "priorCreate":{"dispatch":dispatch,"round":1,"attempt":previous,
                                         "result":"accepted","receipt":format!("/fixture/{launch}.json")},
                          "close":{"dispatch":dispatch,"round":1,"attempt":previous,"result":"completed",
                                   "resourceCleanup":"confirmed","closeOperationId":format!("close:{previous}")},
                          "writerStopEvidence":{"dispatch":dispatch,"round":"1","attempt":previous,
                                                "launchId":launch,"writerTreeStopped":true}}]});
            let previous_message = json!({"dispatch":dispatch,"round":1,"attempt":previous,
                "role":"fixture","id":1,"messageId":"m-legacy","received":false,"report":"old"});
            let current_message = json!({"dispatch":dispatch,"round":1,"attempt":current,
                "role":"fixture","scope":dispatch,"id":2,"messageId":"m-current",
                "state":"unsent","statusVersion":1,"report":"new"});
            fs::write(
                dir.join(format!("{dispatch}.json")),
                serde_json::to_vec(&assignment)?,
            )?;
            let ledger = state.join("messages.json");
            fs::write(
                &ledger,
                serde_json::to_vec(&[&previous_message, &current_message])?,
            )?;

            let assignments =
                scope_assignments(&state, None, None, || false)?.context("missing proof")?;
            let mut inbox = Inbox::open(&state)?;
            let (batch, _) =
                claim_batch(&mut inbox, None, &assignments, 16_384, &mut HashSet::new())?
                    .context("missing current claim")?;
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0]["messageId"], "m-current");
            settle(&mut inbox, &batch, true)?;
            let saved: Vec<Value> = serde_json::from_slice(&fs::read(ledger)?)?;
            assert_eq!(saved[0], previous_message);
            assert_eq!(saved[1]["state"], "received");
            Ok(())
        })();
        let _ = fs::remove_dir_all(state);
        result
    }

    #[test]
    fn startup_relay_rechecks_legacy_owner_proof_under_transport_lock() -> Result<()> {
        let state = env::temp_dir().join(format!("wfc-relay-proof-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let dir = state.join("dispatches");
            fs::create_dir_all(&dir)?;
            let scope = "ours";
            let target = json!({"dispatch":"d-aabbccdd","scope":scope,"role":"fixture",
                "round":1,"attempt":"a-123456789abc"});
            let worker: Identity = serde_json::from_value(target.clone())?;
            let mut history = json!({"dispatch":"d-aabbccde","scope":scope,"role":"fixture",
                "round":1,"attempt":"a-123456789abd"});
            let path = dir.join("d-aabbccde.json");
            fs::write(dir.join("d-aabbccdd.json"), serde_json::to_vec(&target)?)?;
            fs::write(&path, serde_json::to_vec(&history)?)?;
            let proof = scope_assignments(&state, Some(scope), None, || false)?
                .context("missing original scope proof")?;

            // The older marker changes on a different assignment while the
            // relay's unlocked proof is in flight, using its existing locks.
            let writer = transport_lock(&state, Some(scope))?.context("missing writer lock")?;
            history["controllerOwner"] = json!({"owner":"historical fixture"});
            fs::write(&path, serde_json::to_vec(&history)?)?;
            drop(writer);

            let delivery = transport_lock(&state, Some(scope))?.context("missing relay lock")?;
            assert!(proof.namespace_current(&state)?);
            assert!(proof.permits(&dir, &worker));
            assert!(!proof.current_before_claim(&state, || false)?);
            assert!(!state.join("messages.lock").exists());
            drop(delivery);
            assert!(scope_assignments(&state, Some(scope), None, || false).is_err());
            let neighbor = scope_assignments(&state, Some("neighbor"), None, || false)?
                .context("missing neighboring scope proof")?;
            assert!(neighbor.current_before_claim(&state, || false)?);
            Ok(())
        })();
        let _ = fs::remove_dir_all(state);
        result
    }
}
