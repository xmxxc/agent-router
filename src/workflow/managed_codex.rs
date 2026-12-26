//! One foreground owner for a native Codex thread. The app-server owns history
//! and watches its own queue. WFC never edits the rollout or project trust.
use super::{controller, writable_state_dir};
use crate::windows_process::Job;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::windows::io::AsHandle,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

mod delegate;
mod workspace;
pub(super) use delegate::{observe, resume_parked, stop};

pub const USAGE: &str = "wfc codex start TEXT [--title TITLE] [--wait-next | --wait-turns N]\n    wfc codex resume THREAD TEXT [--wait-next | --wait-turns N]\n    wfc codex history THREAD\n    wfc codex delegate --title TITLE --task FILE [--workspace-write] [--questions | --max-questions N] [--park-questions] [--model MODEL] [--effort EFFORT]\n    wfc codex pending\n    wfc codex cancel DISPATCH";
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const TURN_TIMEOUT: Duration = Duration::from_secs(1800);

pub fn run(args: &[OsString]) -> Result<()> {
    let args = args
        .iter()
        .map(|s| s.to_str().context("invalid Codex argument"))
        .collect::<Result<Vec<_>>>()?;
    if matches!(
        args.as_slice(),
        ["-h" | "--help"]
            | [
                "start" | "resume" | "history" | "delegate" | "pending" | "cancel",
                "-h" | "--help"
            ]
            | ["resume", _, "-h" | "--help"]
    ) {
        println!("{USAGE}");
        return Ok(());
    }
    controller::require_controller("codex")?;
    if let ["pending"] = args.as_slice() {
        return emit(
            &json!({"questions":super::messages::parked_questions(&super::state_dir()?)?}),
        );
    }
    if let ["cancel", id] = args.as_slice() {
        return delegate::cancel(id);
    }
    if args.first() == Some(&"delegate") {
        return delegate::run(&args[1..]);
    }
    let (args, additional_turns) = match args.as_slice() {
        [rest @ .., "--wait-next"] => (rest, 1),
        [rest @ .., "--wait-turns", count] => {
            let count = count
                .parse::<std::num::NonZeroU32>()
                .context("--wait-turns requires a positive count")?;
            (rest, count.get())
        }
        args => (args, 0),
    };
    let (args, title) = match args {
        ["start", _, "--title", title] => (&args[..2], Some(valid_title(title)?)),
        _ => (args, None),
    };
    let (requested, prompt) = match args {
        ["start", text] => (None, Some(*text)),
        ["resume", id, text] => (Some(Uuid::parse_str(id)?), Some(*text)),
        ["history", id] if additional_turns == 0 => (Some(Uuid::parse_str(id)?), None),
        _ => bail!("{USAGE}"),
    };
    ensure!(
        prompt.is_none_or(|s| !s.trim().is_empty()),
        "empty Codex prompt"
    );
    ensure!(
        prompt.is_none_or(|s| !s.starts_with('-')),
        "unexpected Codex option. See wfc codex --help"
    );
    session(requested, prompt, title, additional_turns, None)
}

fn session(
    requested: Option<Uuid>,
    prompt: Option<&str>,
    title: Option<&str>,
    additional_turns: u32,
    mut task: Option<&mut delegate::Task>,
) -> Result<()> {
    let cwd = env::current_dir()?;
    let mut owner = requested
        .filter(|_| prompt.is_some())
        .map(lock_thread)
        .transpose()?;
    let mut server = Server::start()?;
    server.task_path = task.as_ref().map(|t| t.path.clone());
    let result = (|| -> Result<()> {
        let mut params = json!({"cwd":cwd, "sandbox":"read-only", "approvalPolicy":"on-request"});
        if task.as_deref().is_some_and(delegate::Task::workspace_write) {
            // Codex can persist trust when opening a writable thread. Check before
            // both start and resume, never by opening a trial writable thread.
            server.require_trust(&cwd)?;
            params["sandbox"] = json!("workspace-write");
            params["config"] = json!({"sandbox_workspace_write": {
                "network_access": false, "writable_roots": [],
                "exclude_tmpdir_env_var": true, "exclude_slash_tmp": true
            }});
        }
        if let Some(model) = task.as_deref().and_then(delegate::Task::requested_model) {
            params["model"] = json!(model);
        }
        let response = if let Some(id) = requested {
            // Check the persisted cwd before resume can change any thread settings.
            let read = server.call(
                "thread/read",
                json!({"threadId":id.to_string(), "includeTurns":prompt.is_none() || task.is_some()}),
            )?;
            verify(&read["thread"], &cwd, Some(id))?;
            if let Some(task) = task.as_deref() {
                task.verify_previous(&read["thread"])?;
            }
            if prompt.is_none() {
                return emit(&read["thread"]);
            }
            params["threadId"] = json!(id.to_string());
            let resumed = server.call("thread/resume", params)?;
            if let Some(task) = task.as_deref() {
                // The resumed sandbox can still reflect trust revoked during resume.
                if task.parks_writable_questions() {
                    server.require_trust(&cwd)?;
                }
                task.verify_previous(&resumed["thread"])?;
            }
            resumed
        } else {
            server.call("thread/start", params)?
        };
        let id = verify(&response["thread"], &cwd, requested)?;
        if owner.is_none() {
            owner = Some(lock_thread(id)?);
        }
        eprintln!("wfc codex thread {id}");
        if let Some(task) = task.as_deref_mut() {
            task.record_thread(id, &response)?;
        } else {
            ensure!(
                response["sandbox"]["type"] == "readOnly",
                "Codex did not confirm read-only sandbox"
            );
        }
        if let Some(name) = title {
            server.call(
                "thread/name/set",
                json!({"threadId":id.to_string(),"name":name}),
            )?;
        }
        let text = prompt.context("missing prompt")?;
        if let Some(task) = task.as_deref() {
            task.begin_answer()?;
        }
        let mut turn = json!({"threadId":id.to_string(), "input":[{"type":"text","text":text}]});
        if let Some(effort) = task.as_deref().and_then(delegate::Task::requested_effort) {
            turn["effort"] = json!(effort);
        }
        let started = server.call("turn/start", turn)?;
        let first = started["turn"]["id"]
            .as_str()
            .context("missing Codex turn id")?;
        if let Some(task) = task.as_deref_mut() {
            task.record_turn(first)?;
        }
        server.completed(id, Some(first), task.is_none())?;
        if let Some(task) = task {
            let read = server.call(
                "thread/read",
                json!({"threadId":id.to_string(),"includeTurns":true}),
            )?;
            verify(&read["thread"], &cwd, Some(id))?;
            delegate::save_report(task, &read["thread"], first)?;
        }
        for _ in 0..additional_turns {
            server.completed(id, None, true)?;
        }
        Ok(())
    })();
    // Even a failed turn needs time to reach native history. Keep ownership
    // until shutdown completes and preserve the original error if both fail.
    let shutdown = server.shutdown();
    drop(owner);
    result.and(shutdown)
}

fn valid_title(title: &str) -> Result<&str> {
    let title = title.trim();
    ensure!(
        !title.is_empty() && !title.starts_with('-') && !title.contains(char::is_control),
        "invalid Codex title"
    );
    Ok(title)
}

fn lock_thread(id: Uuid) -> Result<File> {
    let dir = writable_state_dir()?.join("codex-locks");
    fs::create_dir_all(&dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(id.to_string()))?;
    lock.try_lock()
        .context("cannot acquire Codex thread (already managed by WFC?)")?;
    Ok(lock)
}

fn verify(thread: &Value, cwd: &Path, expected: Option<Uuid>) -> Result<Uuid> {
    let id = Uuid::parse_str(thread["id"].as_str().context("missing Codex thread id")?)?;
    ensure!(
        expected.is_none_or(|want| want == id),
        "Codex returned another thread"
    );
    let actual = Path::new(thread["cwd"].as_str().context("missing Codex cwd")?);
    ensure!(
        actual.is_absolute() && actual.canonicalize()? == cwd.canonicalize()?,
        "Codex thread belongs to a different directory"
    );
    Ok(id)
}

fn emit(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    Ok(out.flush()?)
}

struct Server {
    task_path: Option<PathBuf>,
    child: Child,
    job: Job,
    messages: Receiver<Result<Value>>,
    pending: VecDeque<Value>,
    serial: u64,
}

// The supervisor cannot launch Codex or its descendants until it belongs to
// our kill-on-close Job. Read exactly one byte without buffering any RPC data.
pub fn staged_server(exe: &Path) -> Result<()> {
    controller::require_controller("codex")?;
    ensure!(exe.is_absolute(), "expected an absolute executable path");
    let mut gate = [0];
    File::from(io::stdin().as_handle().try_clone_to_owned()?).read_exact(&mut gate)?;
    ensure!(gate == [1], "invalid Codex launch gate");
    let status = Command::new(exe).args(["app-server", "--stdio"]).status()?;
    ensure!(status.success(), "Codex app-server exited with {status}");
    Ok(())
}

fn executable() -> Result<PathBuf> {
    let exe = PathBuf::from(
        env::var_os("CODEX_APP_RUNTIME_CLI_PATH")
            .context("set CODEX_APP_RUNTIME_CLI_PATH to the absolute path of codex.exe")?,
    );
    ensure!(
        exe.is_absolute() && exe.is_file(),
        "expected an absolute Codex executable path"
    );
    Ok(exe)
}

impl Server {
    fn require_trust(&mut self, cwd: &Path) -> Result<()> {
        let config = self.call(
            "config/read",
            json!({"cwd":cwd,"includeLayers":true,"excludeOrigins":true}),
        )?;
        if !workspace::trusted(&config, cwd) {
            return Err(delegate::Stop::TrustRequired.into());
        }
        Ok(())
    }

    fn start() -> Result<Self> {
        let exe = executable()?;
        let job = Job::new()?;
        let mut command = Command::new(env::current_exe()?);
        controller::strip_credentials(&mut command);
        let mut child = command
            .arg("--windows-codex-server")
            .arg(exe)
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CODEX_MCP_PARENT_BINDING")
            .env_remove("CODEX_MCP_PARENT_PID")
            .env_remove("CODEX_TOOL_CALL_ID")
            .env_remove("WFC_DISPATCH")
            .env_remove("WFC_ATTEMPT")
            .env_remove("WFC_REPORT")
            .env_remove("WFC_TASK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("start Codex app-server")?;
        if let Err(e) = job.assign(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.into());
        }
        let reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, messages) = mpsc::sync_channel(64);
        thread::spawn(move || {
            for line in reader.lines() {
                let msg = line
                    .map_err(anyhow::Error::from)
                    .and_then(|line| Ok(serde_json::from_str(&line)?));
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            task_path: None,
            child,
            job,
            messages,
            pending: VecDeque::new(),
            serial: 0,
        };
        server.child.stdin.as_mut().unwrap().write_all(&[1])?;
        server.call(
            "initialize",
            json!({"clientInfo":{"name":"wfc","title":"WFC","version":env!("CARGO_PKG_VERSION")}}),
        )?;
        server.send(
            json!({"method":"initialized","params":{}}),
            Instant::now() + RPC_TIMEOUT,
        )?;
        Ok(server)
    }

    fn send(&mut self, value: Value, deadline: Instant) -> Result<()> {
        // A stalled server can leave a full pipe. Its Job is torn down on
        // timeout, including when the writer is still blocked in WriteFile.
        let mut stdin = self.child.stdin.take().context("Codex stdin closed")?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = writeln!(stdin, "{value}").and_then(|_| stdin.flush());
            let _ = tx.send(result.map(|_| stdin));
        });
        self.child.stdin = Some(
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("Codex request write timed out")??,
        );
        Ok(())
    }

    fn receive(&self, deadline: Instant) -> Result<Value> {
        ensure!(Instant::now() < deadline, "Codex app-server timed out");
        let msg = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "Codex app-server timed out");
            let wait = if self.task_path.is_some() {
                left.min(Duration::from_millis(250))
            } else {
                left
            };
            match self.messages.recv_timeout(wait) {
                Ok(value) => break value?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(path) = &self.task_path {
                        ensure!(
                            super::read_record(path)?["codexTask"]["cancelRequested"] != true,
                            "Codex task cancelled"
                        );
                    }
                }
                Err(e) => return Err(e).context("Codex app-server stopped or timed out"),
            }
        };
        // Never synthesize an approval, credential or answer for a server request.
        if msg.get("id").is_some() && msg.get("method").is_some() {
            let stop = match msg["method"].as_str() {
                Some(
                    "item/commandExecution/requestApproval"
                    | "item/fileChange/requestApproval"
                    | "item/permissions/requestApproval"
                    | "execCommandApproval"
                    | "applyPatchApproval",
                ) => delegate::Stop::Approval,
                _ => delegate::Stop::Interaction,
            };
            return Err(
                anyhow::Error::new(stop).context("Codex requires interaction, resume manually")
            );
        }
        Ok(msg)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.serial += 1;
        let deadline = Instant::now() + RPC_TIMEOUT;
        self.send(
            json!({"id":self.serial,"method":method,"params":params}),
            deadline,
        )?;
        loop {
            let mut msg = self.receive(deadline)?;
            if msg["id"] == self.serial {
                ensure!(
                    msg["error"].is_null(),
                    "Codex {method} failed (code {})",
                    msg["error"]["code"]
                );
                return msg
                    .get_mut("result")
                    .map(Value::take)
                    .context("missing Codex result");
            }
            // JSON-RPC notifications may precede the response to turn/start.
            if method == "turn/start"
                && matches!(
                    msg["method"].as_str(),
                    Some("turn/started" | "turn/completed")
                )
            {
                self.pending.push_back(msg);
            }
        }
    }

    fn completed(&mut self, id: Uuid, first: Option<&str>, print: bool) -> Result<()> {
        let deadline = Instant::now() + TURN_TIMEOUT;
        let id = id.to_string();
        let mut target = first.map(str::to_owned);
        loop {
            let msg = match self.pending.pop_front() {
                Some(msg) => msg,
                None => self.receive(deadline)?,
            };
            let params = &msg["params"];
            if params["threadId"] != id {
                continue;
            }
            let turn = &params["turn"];
            match msg["method"].as_str() {
                Some("turn/started") if target.is_none() => {
                    target = Some(
                        turn["id"]
                            .as_str()
                            .context("missing wake turn id")?
                            .to_owned(),
                    );
                }
                Some("turn/completed")
                    if target.is_some() && turn["id"].as_str() == target.as_deref() =>
                {
                    if print {
                        emit(&json!({"threadId":id,"turnId":target,"status":turn["status"]}))?;
                    }
                    if turn["status"] == "failed" {
                        return Err(anyhow::Error::new(delegate::Stop::Failed)
                            .context("Codex turn ended with status failed"));
                    }
                    ensure!(
                        turn["status"] == "completed",
                        "Codex turn ended with status {}",
                        turn["status"]
                    );
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    fn shutdown(mut self) -> Result<()> {
        self.child.stdin.take();
        // Allow Codex to flush native history before tearing down its Job.
        for _ in 0..50 {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "Codex supervisor exited with {status}");
                return self.job.stop().context("stop Codex descendants");
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.job.stop()?;
        bail!("Codex did not shut down cleanly, check history before retrying")
    }
}
