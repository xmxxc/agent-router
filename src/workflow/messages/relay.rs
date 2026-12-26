//! Persist the claim before crossing the transport boundary. Only the exact
//! still-outstanding claim can be settled when the transport returns.
mod codex;
#[cfg(windows)]
pub(in crate::workflow) use codex::codex_home;
mod codex_backoff;
mod codex_direct;
mod codex_socket;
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
    body_hash, message_boundary,
    receipt::{RelayClaim, RelayDestination, RelayMode},
    spaced_json, Inbox, Message, State,
};
#[cfg(windows)]
use super::CodexController;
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
    process::Command,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use {super::recovery::Scan, crate::workflow::worker_owner, std::os::unix::fs::OpenOptionsExt};

#[cfg(target_os = "linux")]
pub const USAGE: &str = "wfc relay (--codex | --codex-thread UUID | --opencode-url URL --opencode-session ID) [--queue | --codex-socket PATH] [--scope NAME] [--for SECONDS] [--detach] [--stall-after SECONDS] [--owner-token TOKEN]\nCodex delivery defaults to direct delivery to the live thread. Use --queue for the Codex queue.";
#[cfg(windows)]
pub const USAGE: &str = "wfc relay (--codex | --codex-thread UUID) [--queue | --codex-socket PATH] [--scope NAME] [--for SECONDS] [--detach] [--owner-token TOKEN]\nCodex delivery defaults to direct delivery to the live thread. Use --queue for the Codex queue.";

pub struct Relay<'a> {
    scope: Option<&'a str>,
    target: Target<'a, Option<&'a str>>,
    queue: bool,
    codex_socket: Option<&'a Path>,
    detach: bool,
    lifetime: Option<Duration>,
    #[cfg(target_os = "linux")]
    stall: Option<Duration>,
    owner_token: Option<&'a str>,
}

#[cfg(windows)]
pub(crate) struct CodexTask<'a> {
    pub executable: &'a Path,
    pub launch: Box<dyn FnOnce() -> Result<String> + 'a>,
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
    fn resolve(self) -> Result<Target<'a, codex::Controller>> {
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
        let mut queue = false;
        let mut detach = false;
        let mut opts = std::collections::BTreeMap::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let flag = arg.to_str().context("invalid relay option")?;
            match flag {
                "--codex" if !codex => codex = true,
                "--queue" if !queue => queue = true,
                "--detach" if !detach => detach = true,
                "--codex-thread" | "--opencode-url" | "--opencode-session" | "--scope"
                | "--for" | "--stall-after" | "--owner-token" | "--codex-socket" => {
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
        let codex_socket = opts.get("--codex-socket").map(|p| Path::new(*p));
        ensure!(!queue || matches!(&target, Target::Codex(_)), "--queue requires a Codex target");
        if let Some(socket) = codex_socket {
            ensure!(
                !queue && matches!(&target, Target::Codex(_)) && socket.is_absolute(),
                "--codex-socket requires a direct Codex target and an absolute socket path"
            );
        }
        Ok(Self {
            scope: opts.get("--scope").copied(),
            target,
            queue,
            codex_socket,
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
            #[cfg(windows)]
            None,
        )
    }

    #[cfg(windows)]
    pub(crate) fn run_task(scope: &str, task: CodexTask<'_>) -> Result<()> {
        let args = ["--codex", "--queue", "--scope", scope, "--for", "1800"].map(OsString::from);
        Relay::parse(&args)?.run_inner(false, Some(task))
    }

    fn run_inner(
        self,
        #[cfg(windows)] detached: bool,
        #[cfg(windows)] task: Option<CodexTask<'_>>,
    ) -> Result<()> {
        let state = writable_state_dir()?;
        let token = controller::token(self.owner_token);
        let preflight = || {
            ensure_state_writable(&state)?;
            controller::Owners::read(&state)?.preflight(self.scope, token.as_deref(), "relay")
        };
        preflight()?;
        let target = self.target.resolve()?;
        let destination = match &target {
            Target::Codex(target) => ("thread", target.thread.as_str()),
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
                Target::Codex(target) => cmd.args(["--codex-thread", &target.thread]),
                #[cfg(target_os = "linux")]
                Target::OpenCode(target) => cmd.args([
                    "--opencode-url",
                    target.url,
                    "--opencode-session",
                    target.session,
                ]),
            };
            if self.queue {
                cmd.arg("--queue");
            }
            if let Some(socket) = self.codex_socket {
                cmd.arg("--codex-socket").arg(socket);
            }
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
            cmd.env("WFC_STATE", &state);
            #[cfg(target_os = "linux")]
            {
                cmd.stdout(out.try_clone()?).stderr(out);
                worker_owner::new_session(&mut cmd);
                let child = cmd.stdin(std::process::Stdio::null()).spawn()?;
                println!("{}", json!({"pid":child.id(),"log":log}));
            }
            #[cfg(windows)]
            start_detached(&cmd, &out, &state, &log, self.scope, destination)?;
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
        let channel = match &target {
            Target::Codex(target) => codex_direct::destination(target, self.codex_socket, self.queue)?,
            #[cfg(target_os = "linux")]
            Target::OpenCode(target) => RelayDestination {
                mode: RelayMode::OpenCode,
                target: target.session.to_owned(),
                opencode_url: Some(target.url.to_owned()),
                codex_home: None,
                rollout: None,
                socket: None,
            },
        };
        channel.validate()?;
        // A one-shot task starts only after its original thread and return
        // channel have been validated and registered. Its turn has its own timeout.
        #[cfg(windows)]
        let program = task.as_ref().map(|task| task.executable);
        #[cfg(windows)]
        let until = if let Some(task) = task {
            let dispatch = (task.launch)()?;
            assignments = scope_assignments(&state, self.scope, None, || false)?
                .context("cannot refresh task authorization")?;
            Some(dispatch)
        } else {
            None
        };
        let start = Instant::now();
        let remaining = || {
            self.lifetime
                .map_or(Duration::MAX, |d| d.saturating_sub(start.elapsed()))
        };
        let mut budget = match &target {
            Target::Codex(_) if !self.queue => 128 * 1024,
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
            Target::Codex(target) => Some(codex_backoff::Backoff::new(&state, &target.thread)?),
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
        let mut checked = HashMap::new();
        #[cfg(windows)]
        let mut stop_watch = super::windows_stop::Watch::default();
        #[cfg(windows)]
        let mut queue_activity = codex::QueueActivity::default();
        while !remaining().is_zero() {
            preflight()?;
            #[cfg(windows)]
            if let Some(dispatch) = &until {
                if super::history(&state, dispatch)?.iter().rev()
                    .find(|row| row["to"] == "controller")
                    .is_some_and(|row| row["delivered"] == true || row["withdrawn"] == true) {
                    return Ok(());
                }
            }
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
                (Some(backoff), Some(_)) => backoff.try_ready(self.queue)?,
                _ => None,
            };
            #[cfg(windows)]
            let mut more_stops = false;
            let work = match &order {
                Some(_)
                    if assignments.current_before_claim(&state, || remaining().is_zero())? =>
                {
                    match Inbox::try_open(&state)? {
                        Some(mut inbox) if assignments.namespace_current(&state)? => {
                            preflight()?;
                            #[cfg(windows)]
                            if self.scope.is_some() || !assignments.restricted {
                                stop_watch.recover(&mut inbox, None, self.scope)?;
                                more_stops = stop_watch.in_progress();
                            }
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
                                let pending = Pending::read(&inbox, self.scope, &channel, &assignments);
                                checked.retain(|key, _| pending.batches.contains_key(key));
                                let batch = plan_batch(
                                    &inbox,
                                    self.scope,
                                    &assignments,
                                    &channel,
                                    &pending.scopes,
                                    budget,
                                    &mut diagnosed,
                                    #[cfg(windows)]
                                    detached,
                                )?;
                                if let Some(batch) = batch {
                                    #[cfg(target_os = "linux")]
                                    ensure!(claim_batch(&mut inbox, &batch.0, &batch.2)?, "relay batch changed under inbox lock");
                                    Some(RelayWork::Send(batch))
                                } else {
                                    pending.batches.into_iter().find_map(|(key, batch)| {
                                        if checked.get(&key).is_none_or(|last: &Instant| last.elapsed() >= Duration::from_secs(2)) {
                                            checked.insert(key.clone(), Instant::now());
                                            if let Some(batch) = batch {
                                                return Some(RelayWork::Reconcile(batch.0, batch.1));
                                            }
                                            eprintln!("router relay: unresolved message {key} lacks original target evidence; resolve it before sending more for its scope");
                                        }
                                        None
                                    })
                                }
                            }
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(RelayWork::Reconcile(claim, batch)) = &work {
                let ids: Vec<_> = batch.iter().filter_map(|m| m["messageId"].as_str()).collect();
                match codex_direct::reconcile(claim, remaining().min(timeout).min(Duration::from_secs(1))) {
                    Ok(true) => {
                        if let Some(mut inbox) = Inbox::try_open(&state)? {
                            preflight()?;
                            settle(&mut inbox, batch, Outcome::Delivered)?;
                            eprintln!("router relay: Codex read back pending {ids:?} in original thread {}", claim.destination.target);
                            continue;
                        }
                        checked.remove(&claim.client_id);
                    }
                    Ok(false) => eprintln!(
                        "router relay: delivery unresolved for {ids:?} in Codex thread {}; overlapping scope remains blocked",
                        claim.destination.target
                    ),
                    Err(error) => eprintln!(
                        "router relay: cannot check pending {ids:?} in Codex thread {}: {error:#}",
                        claim.destination.target
                    ),
                }
            } else if let Some(RelayWork::Send((batch, text, claim))) = work {
                ensure_state_writable(&state)?;
                let limit = remaining().min(timeout);
                let mut direct_error = None;
                // Windows probes the live thread before recording an attempt.
                // Keep the transport locks, but let workers and wait publish or
                // consume messages while Codex is answering the read-only RPC.
                let authorize = || -> Result<bool> {
                    #[cfg(windows)]
                    {
                        if !assignments.current_before_claim(&state, || remaining().is_zero())? {
                            return Ok(false);
                        }
                        let Some(mut inbox) = Inbox::try_open(&state)? else { return Ok(false) };
                        preflight()?;
                        if !assignments.namespace_current(&state)? || remaining().is_zero() {
                            return Ok(false);
                        }
                        // New receipts can arrive during thread/read without
                        // changing any assignment. Replan under the claim
                        // lock so they share the same wake if they fit.
                        let pending = Pending::read(&inbox, self.scope, &channel, &assignments);
                        let current = plan_batch(
                            &inbox, self.scope, &assignments, &channel, &pending.scopes,
                            budget, &mut diagnosed.clone(), detached,
                        )?;
                        if !current.is_some_and(|(views, _, _)| views == batch) {
                            return Ok(false);
                        }
                        claim_batch(&mut inbox, &batch, &claim)
                    }
                    #[cfg(target_os = "linux")]
                    {
                        preflight()?;
                        Ok(true)
                    }
                };
                let outcome = match &target {
                    #[cfg(windows)]
                    Target::Codex(target)
                        if self.queue && (queue_activity.busy(&target.rollout)? || !authorize()?) =>
                    {
                        Outcome::Deferred
                    }
                    Target::Codex(target) if self.queue => {
                        let scope_lock = order
                            .as_ref()
                            .and_then(|(_, scope_lock)| scope_lock.as_ref());
                        codex::queue(
                            &target.thread,
                            &batch,
                            &text,
                            limit,
                            scope_lock,
                            target_lock.as_ref().expect("Codex claim holds target lock"),
                            #[cfg(windows)]
                            program,
                        )?
                    }
                    Target::Codex(_) => {
                        let (outcome, diagnostic) = codex_direct::deliver(
                            &claim,
                            &batch,
                            &text,
                            limit,
                            authorize,
                        );
                        direct_error = diagnostic;
                        outcome
                    }
                    #[cfg(target_os = "linux")]
                    Target::OpenCode(target) => target.deliver(&text, limit),
                };
                if !matches!(outcome, Outcome::Uncertain | Outcome::Deferred) {
                    loop {
                        if let Some(mut inbox) = Inbox::try_open(&state)? {
                            settle(&mut inbox, &batch, outcome)?;
                            break;
                        }
                        ensure!(
                            !remaining().is_zero(),
                            "timeout settling relay result; claim remains unknown"
                        );
                        std::thread::sleep(remaining().min(Duration::from_millis(10)));
                    }
                }
                if let Some(err) = direct_error {
                    return Err(err);
                }
                if let Some(thread) = match &target {
                    Target::Codex(target) => Some(&target.thread),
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
                    more_stops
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
        #[cfg(windows)]
        ensure!(
            until.is_none(),
            "Codex delivery timed out, check status before retrying"
        );
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn run_detached(args: &[OsString]) -> Result<()> {
    use std::io::Read;
    let mut stage = [0];
    {
        let mut input = std::io::stdin().lock();
        crate::windows_process::observe_staging(&mut input)?;
        input
            .read_exact(&mut stage)
            .context("read detached relay staging grant")?;
    }
    ensure!(stage == *b"0", "invalid detached relay staging grant");
    controller::require_controller("relay")?;
    let relay = Relay::parse(args)?;
    ensure!(!relay.detach, "detached relay cannot detach again");
    relay.run_inner(true, None)
}

#[cfg(windows)]
fn start_detached(
    command: &Command,
    stderr_log: &File,
    state: &Path,
    log: &Path,
    scope: Option<&str>,
    destination: (&str, &str),
) -> Result<()> {
    use crate::windows_process as process;
    use std::{io::Write, os::windows::io::AsRawHandle};

    let mut child = process::background(command, Some(stderr_log))?;
    let result = (|| {
        let identity = process::identity(child.id(), child.as_raw_handle())?;
        let mut grant = child.stdin.take().context("missing relay startup pipe")?;
        // The child can register only after the shared staging check passes.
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
            child.stop()?;
        }
    }
    result
}

// Serialize queue submissions that can overlap, without holding the inbox lock
// across an external call. Scoped senders still progress on independent scopes.
pub(super) fn transport_lock(state: &Path, scope: Option<&str>) -> Result<Option<(File, Option<File>)>> {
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
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Outcome {
    Delivered = 0,
    Failed = 20,
    Missing = 21,
    Uncertain = 22,
    TooLong = 23,
    TargetFull = 24,
    Deferred = 25,
}

enum RelayWork {
    Send((Vec<Value>, String, RelayClaim)),
    Reconcile(RelayClaim, Vec<Value>),
}

#[derive(Default)]
struct Pending {
    scopes: HashSet<String>,
    batches: std::collections::BTreeMap<String, Option<(RelayClaim, Vec<Value>)>>,
}

impl Pending {
    fn read(inbox: &Inbox, scope: Option<&str>, channel: &RelayDestination, assignments: &ScopeAssignments) -> Self {
        let mut pending = Self::default();
        if channel.mode == RelayMode::OpenCode {
            return pending;
        }
        for message in &inbox.messages {
            let message_scope = message.worker.scope();
            if message.delivery.state != State::Unknown
                || !message.is_controller_message()
                // The answer can no longer be delivered. Keep its audit
                // record, but do not fence the subsequent stop notice.
                || message.additional_fields.get("withdrawn") == Some(&Value::Bool(true))
                || message.legacy_body.is_some()
                || scope.is_some_and(|scope| scope != message_scope)
            {
                continue;
            }
            if let Some(claim) = &message.relay_claim {
                if claim.refused || claim.destination.target != channel.target
                    || claim.destination.codex_home != channel.codex_home
                {
                    continue;
                }
                pending.scopes.insert(message_scope.to_owned());
                if claim.version == message.delivery.status_version
                    && claim.scope == message_scope
                    && (!cfg!(windows) || claim.destination.rollout == channel.rollout)
                    && assignments.permits(&inbox.dir.join("dispatches"), message, channel)
                {
                    let batch = pending.batches.entry(claim.client_id.clone())
                        .or_insert_with(|| Some((claim.clone(), Vec::new())));
                    if let Some((first, messages)) = batch {
                        if first.destination == claim.destination && first.payload_hash == claim.payload_hash {
                            messages.push(message.view_at(State::Unknown, claim.version));
                        } else {
                            *batch = None;
                        }
                    }
                }
            } else {
                // Upgraded unknown receipts have no reliable destination.
                pending.scopes.insert(message_scope.to_owned());
                pending.batches.insert(message.message_id.clone(), None);
            }
        }
        pending
    }
}

fn plan_batch(
    inbox: &Inbox,
    scope: Option<&str>,
    assignments: &ScopeAssignments,
    channel: &RelayDestination,
    blocked_scopes: &HashSet<String>,
    budget: usize,
    diagnosed: &mut HashSet<u64>,
    #[cfg(windows)] detached: bool,
) -> Result<Option<(Vec<Value>, String, RelayClaim)>> {
    let mut messages = Vec::new();
    let mut batch_scope = scope;
    let mut text = String::from(PREFIX);
    let dispatches = inbox.dir.join("dispatches");
    for m in &inbox.messages {
        if !m.claimable() || batch_scope.is_some_and(|s| s != m.worker.scope())
            || blocked_scopes.contains(m.worker.scope()) {
            continue;
        }
        if !assignments.permits(&dispatches, m, channel) {
            continue;
        }
        let view = m.view_at(State::Unknown, m.delivery.next_version()?);
        let envelope = envelope(&view);
        let size = argument_size(PREFIX) + argument_size(&envelope) + argument_size(SUFFIX) + 1;
        if size > budget {
            if diagnosed.insert(m.id) {
                let message = format!("router relay: message {} ({}) needs {size} bytes, limit {budget}; available to wait", m.id, m.message_id);
                #[cfg(windows)]
                if detached {
                    // Detached stdout belongs to the staging pipe. Stderr is relay.log.
                    eprintln!("{message}");
                    continue;
                }
                println!("{message}");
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
        if cfg!(windows) {
            batch_scope.get_or_insert(m.worker.scope());
        }
        messages.push(view);
    }
    if messages.is_empty() {
        return Ok(None);
    }
    text.push_str(SUFFIX);
    let claim = RelayClaim {
        destination: channel.clone(),
        scope: String::new(),
        client_id: format!("wfc:{}:{}", messages[0]["messageId"].as_str().unwrap(), messages[0]["statusVersion"]),
        payload_hash: body_hash(&text),
        version: 0,
        refused: false,
    };
    Ok(Some((messages, text, claim)))
}

fn claim_batch(inbox: &mut Inbox, messages: &[Value], claim: &RelayClaim) -> Result<bool> {
    let mut claimed = messages.iter().peekable();
    for message in &mut inbox.messages {
        if let Some(view) = claimed.next_if(|view| view["id"].as_u64() == Some(message.id)) {
            if !message.claimable()
                || message.view_at(State::Unknown, message.delivery.next_version()?) != *view
            {
                return Ok(false);
            }
            let mut claim = claim.clone();
            message.claim(State::Unknown)?;
            claim.scope = message.worker.scope().to_owned();
            claim.version = message.delivery.status_version;
            message.relay_claim = Some(claim);
        }
    }
    if claimed.next().is_some() {
        return Ok(false);
    }
    inbox
        .save()
        .context("claim controller messages for relay")?;
    Ok(true)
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
    #[cfg(windows)]
    codex_controller: Option<CodexController>,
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

    fn permits(&self, dir: &Path, message: &Message, _channel: &RelayDestination) -> bool {
        let worker = &message.worker;
        let proof = self.proofs.get(&worker.dispatch);
        #[cfg(windows)]
        if message.requires_parked_controller()
            && proof
                .and_then(|proof| proof.codex_controller.as_ref())
                .is_none_or(|controller| controller.home.is_none())
        {
            return false;
        }
        if let Some(proof) = proof {
            #[cfg(windows)]
            if proof.codex_controller.as_ref().is_some_and(|controller| {
                controller.cancelled
                    || !controller.matches(&_channel.target, _channel.codex_home.as_deref())
            }) {
                return false;
            }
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
                    #[cfg(windows)]
                    codex_controller: generations.assigned().and_then(CodexController::from_row),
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

fn settle(inbox: &mut Inbox, batch: &[Value], outcome: Outcome) -> Result<()> {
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
            if outcome == Outcome::TargetFull {
                if let Some(claim) = &mut m.relay_claim {
                    claim.refused = true;
                    m.original_row = None;
                }
            } else {
                m.advance_delivery(if outcome == Outcome::Delivered {
                    State::Received
                } else {
                    State::Unsent
                })?;
            }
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

    fn channel(state: &Path) -> RelayDestination {
        RelayDestination {
            mode: RelayMode::Direct,
            target: "fixture-thread".into(),
            codex_home: Some(state.to_owned()),
            rollout: Some(state.join("rollout.jsonl")),
            socket: Some(state.join("control.sock")),
            #[cfg(windows)]
            socket_explicit: false,
            opencode_url: None,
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
            let channel = channel(&state);
            let (batch, _, claim) = plan_batch(
                &inbox,
                None,
                &assignments,
                &channel,
                &HashSet::new(),
                16_384,
                &mut HashSet::new(),
                #[cfg(windows)]
                false,
            )?
            .context("missing current claim")?;
            assert!(claim_batch(&mut inbox, &batch, &claim)?);
            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0]["messageId"], "m-current");
            settle(&mut inbox, &batch, Outcome::Delivered)?;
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
            let message = Message::new(1, serde_json::from_value(target.clone())?, None);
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
            assert!(proof.permits(&dir, &message, &channel(&state)));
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
