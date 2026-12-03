//! Talk to the owner of a live Codex thread through the native control socket.
use super::{codex, Outcome};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_LIMIT: u64 = 8 * 1024 * 1024;

pub(super) fn deliver(
    target: &codex::Controller,
    socket: Option<&Path>,
    messages: &[Value],
    text: &str,
    limit: Duration,
    authorize: impl FnOnce() -> Result<()>,
) -> (Outcome, Option<anyhow::Error>) {
    let ids: Vec<_> = messages
        .iter()
        .map(|m| m["messageId"].as_str().unwrap())
        .collect();
    let mut crossed_boundary = false;
    let outcome = (|| -> Result<()> {
        let start = Instant::now();
        let remaining = || limit.saturating_sub(start.elapsed());
        let thread = &target.thread;
        let home = codex::codex_home()?;
        ensure!(!remaining().is_zero(), "delivery window expired");
        let mut client = Client::connect(&home, socket)?;
        let initialized = client.request(
            "initialize",
            json!({"clientInfo":{"name":"wfc","version":env!("CARGO_PKG_VERSION")}}),
            remaining().min(RPC_TIMEOUT),
        )?;
        ensure!(
            same_path(&initialized["codexHome"], &home),
            "app-server Codex home mismatch"
        );
        client.send(json!({"method":"initialized"}))?;

        let snapshot = client.thread(thread, false, remaining())?;
        ensure!(
            snapshot["id"] == thread.as_str() && same_path(&snapshot["path"], &target.rollout),
            "app-server thread or rollout identity mismatch"
        );
        let expected_turn = match snapshot["status"]["type"].as_str() {
            Some("active") => client
                .turns(thread, remaining())?
                .iter()
                .find(|turn| turn["status"] == "inProgress")
                .and_then(|turn| turn["id"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .context("active thread has no identifiable turn")
                .map(Some)?,
            Some("idle") => None,
            Some("notLoaded") => bail!("thread is not loaded by this app-server"),
            _ => bail!("app-server did not report a deliverable thread status"),
        };

        let client_id = format!("wfc:{}:{}", ids[0], messages[0]["statusVersion"]);
        let mut params = json!({
            "threadId":thread,
            "clientUserMessageId":client_id,
            "input":[{"type":"text","text":text,"text_elements":[]}]
        });
        let method = if let Some(turn) = &expected_turn {
            params["expectedTurnId"] = json!(turn);
            "turn/steer"
        } else {
            "turn/start"
        };
        // The scope and target locks are held. Recheck the lease after the
        // read-only RPCs, immediately before posting the saved claim.
        authorize()?;
        ensure!(
            !remaining().is_zero(),
            "delivery window expired before {method}"
        );
        crossed_boundary = true;
        let response = client.request(method, params, (remaining() / 2).min(RPC_TIMEOUT));
        let mut turn_id = expected_turn;
        match response {
            Ok(value) => {
                let accepted = if method == "turn/steer" {
                    value["turnId"].as_str()
                } else {
                    value["turn"]["id"].as_str()
                };
                if let Some(accepted) = accepted.filter(|id| {
                    !id.is_empty() && turn_id.as_deref().is_none_or(|expected| *id == expected)
                }) {
                    eprintln!("router relay: Codex {method} accepted {ids:?} for thread {thread} turn {accepted}");
                    turn_id = Some(accepted.to_owned());
                }
            }
            Err(error) if error.downcast_ref::<Refusal>().is_some_and(Refusal::definite) => {
                crossed_boundary = false;
                return Err(error);
            }
            Err(error) => eprintln!("router relay: Codex {method} acceptance unconfirmed for thread {thread} {ids:?}: {error:#}"),
        }

        loop {
            // A turn response only confirms admission. Poll history for the
            // exact user input using the per-claim client ID and original body.
            let turns = client
                .turns(thread, remaining())
                .context("read back submitted input")?;
            if let Some(found) = turns.iter().find_map(|turn| {
                let id = turn["id"].as_str()?;
                if turn_id.as_deref().is_some_and(|expected| expected != id) {
                    return None;
                }
                turn["items"]
                    .as_array()?
                    .iter()
                    .any(|item| {
                        item["type"] == "userMessage"
                            && item["clientId"] == client_id.as_str()
                            && item["content"]
                                .as_array()
                                .is_some_and(|content| content.len() == 1)
                            && item["content"][0]["type"] == "text"
                            && item["content"][0]["text"] == text
                    })
                    .then_some(id)
            }) {
                eprintln!("router relay: Codex read back {ids:?} in thread {thread} turn {found}");
                return Ok(());
            }
            ensure!(
                !remaining().is_zero(),
                "user message was not visible before the deadline"
            );
            thread::sleep(remaining().min(Duration::from_millis(100)));
        }
    })();

    match outcome {
        Ok(()) => (Outcome::Delivered, None),
        Err(error) => {
            let (outcome, status) = if crossed_boundary {
                (
                    Outcome::Uncertain,
                    "delivery uncertain; verify the original thread before resolving",
                )
            } else {
                (
                    Outcome::Failed,
                    "direct delivery unavailable or rejected; messages stay waiting",
                )
            };
            (
                outcome,
                Some(error.context(format!("Codex thread {} {ids:?}: {status}", target.thread))),
            )
        }
    }
}

fn same_path(remote: &Value, local: &Path) -> bool {
    remote
        .as_str()
        .and_then(|p| fs::canonicalize(p).ok())
        .zip(fs::canonicalize(local).ok())
        .is_some_and(|(remote, local)| remote == local)
}

#[derive(Debug)]
struct Refusal {
    code: i64,
    reason: &'static str,
}

impl Refusal {
    fn definite(&self) -> bool {
        matches!(self.code, -32600 | -32601 | -32602)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.reason, self.code)
    }
}

impl std::error::Error for Refusal {}

struct Client {
    _process: Proxy,
    write: SyncSender<Vec<u8>>,
    read: Receiver<Value>,
    id: u64,
    legacy_history: bool,
}

impl Client {
    fn connect(home: &Path, socket: Option<&Path>) -> Result<Self> {
        let mut process = Proxy::start(home, socket).context("start codex app-server proxy")?;
        let mut stdin = process.child.stdin.take().context("missing proxy stdin")?;
        let mut stdout = BufReader::new(
            process
                .child
                .stdout
                .take()
                .context("missing proxy stdout")?,
        );
        let (write, outgoing) = mpsc::sync_channel::<Vec<u8>>(2);
        let (incoming, read) = mpsc::sync_channel(8);
        thread::Builder::new().spawn(move || {
            while let Ok(frame) = outgoing.recv() {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
            }
        })?;
        thread::Builder::new().spawn(move || {
            let mut line = Vec::new();
            loop {
                line.clear();
                if stdout
                    .by_ref()
                    .take(FRAME_LIMIT)
                    .read_until(b'\n', &mut line)
                    .is_err()
                    || line.last() != Some(&b'\n')
                {
                    break;
                }
                let Ok(packet) = serde_json::from_slice::<Value>(&line) else {
                    break;
                };
                // Notifications and server requests belong to the original
                // chat. This client only consumes replies to its own RPCs.
                if packet.get("method").is_none() && incoming.send(packet).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            _process: process,
            write,
            read,
            id: 0,
            legacy_history: false,
        })
    }

    fn send(&self, packet: Value) -> Result<()> {
        let mut frame = serde_json::to_vec(&packet)?;
        frame.push(b'\n');
        self.write
            .try_send(frame)
            .map_err(|_| anyhow!("proxy write unavailable"))
    }

    fn request(&mut self, method: &str, params: Value, budget: Duration) -> Result<Value> {
        let start = Instant::now();
        let result = (|| {
            ensure!(!budget.is_zero(), "request deadline expired");
            self.id += 1;
            self.send(json!({"id":self.id,"method":method,"params":params}))?;
            loop {
                let budget = budget.saturating_sub(start.elapsed());
                ensure!(!budget.is_zero(), "proxy reply timed out");
                let packet = self.read.recv_timeout(budget).context("read proxy reply")?;
                if packet["id"].as_u64() != Some(self.id) {
                    continue;
                }
                if let (Some(code), None) = (packet["error"]["code"].as_i64(), packet.get("result"))
                {
                    // Avoid logging arbitrary server text or receipt content.
                    let reason = match (code, packet["error"]["message"].as_str().unwrap_or("")) {
                        (-32601, _) => "method unsupported",
                        (-32602, _) => "invalid parameters",
                        (-32600, "no active turn to steer") => "no active turn to steer",
                        (-32600, msg) if msg.starts_with("expected active turn id ") => {
                            "active turn changed"
                        }
                        (-32600, msg) if msg.starts_with("thread not found: ") => {
                            "thread not loaded"
                        }
                        (-32600, _) => "invalid request",
                        _ => "app-server error",
                    };
                    return Err(Refusal { code, reason }.into());
                }
                ensure!(packet.get("error").is_none(), "invalid app-server reply");
                return packet
                    .get("result")
                    .cloned()
                    .context("missing app-server result");
            }
        })();
        result.with_context(|| method.to_owned())
    }

    fn thread(&mut self, thread: &str, include_turns: bool, budget: Duration) -> Result<Value> {
        let result = self.request(
            "thread/read",
            json!({"threadId":thread,"includeTurns":include_turns}),
            budget.min(RPC_TIMEOUT),
        )?;
        ensure!(
            result["thread"]["id"] == thread,
            "thread/read returned a different thread"
        );
        Ok(result["thread"].clone())
    }

    fn turns(&mut self, thread: &str, budget: Duration) -> Result<Vec<Value>> {
        let start = Instant::now();
        if !self.legacy_history {
            match self.request(
                "thread/turns/list",
                json!({"threadId":thread,"limit":3,"itemsView":"full"}),
                budget.min(RPC_TIMEOUT),
            ) {
                Ok(result) => {
                    return result["data"]
                        .as_array()
                        .cloned()
                        .context("invalid turn history")
                }
                Err(error)
                    if error
                        .downcast_ref::<Refusal>()
                        .is_some_and(|error| error.code == -32601) =>
                {
                    self.legacy_history = true;
                }
                Err(error) => return Err(error),
            }
        }
        self.thread(thread, true, budget.saturating_sub(start.elapsed()))?["turns"]
            .as_array()
            .cloned()
            .context("invalid turn history")
    }
}

struct Proxy {
    child: Child,
    #[cfg(target_os = "linux")]
    _guard: std::io::PipeWriter,
    #[cfg(windows)]
    job: crate::windows_process::Job,
}

impl Proxy {
    fn start(home: &Path, socket: Option<&Path>) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let mut command = Command::new("codex");
        #[cfg(windows)]
        let mut command = Command::new(super::windows_queue::codex_program()?);

        command
            .args(["app-server", "proxy"])
            .env("CODEX_HOME", home);
        if let Some(socket) = socket {
            command.arg("--sock").arg(socket);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        crate::workflow::controller::strip_credentials(&mut command);

        #[cfg(target_os = "linux")]
        {
            crate::workflow::worker_owner::new_session(&mut command);
            let guard = super::queue_owner::guard_group(&mut command)?;
            Ok(Self {
                child: command.spawn()?,
                _guard: guard,
            })
        }
        #[cfg(windows)]
        {
            use crate::windows_process::{Job, NO_WINDOW};
            use std::os::windows::process::CommandExt;
            command.creation_flags(NO_WINDOW);
            let job = Job::new()?;
            let mut child = command.spawn()?;
            if let Err(error) = job.assign(&child) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("assign Codex proxy to Windows Job");
            }
            Ok(Self { child, job })
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            // The unreaped leader pins the group, including when the npm
            // wrapper exits before its executable.
            let _ = super::queue_owner::stop_group(&mut self.child);
        }
        #[cfg(windows)]
        {
            if self.job.stop().is_err() {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }
}
