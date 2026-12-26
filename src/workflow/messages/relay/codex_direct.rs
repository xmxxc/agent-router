use super::{codex, codex_socket::Connection, Outcome};
use crate::workflow::messages::{
    body_hash,
    receipt::{RelayClaim, RelayDestination, RelayMode},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

const RPC_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn destination(
    target: &codex::Controller,
    socket: Option<&Path>,
    queue: bool,
) -> Result<RelayDestination> {
    let home = std::path::absolute(codex::codex_home()?)?;
    #[cfg(windows)]
    let socket_explicit = socket.is_some();
    let socket = socket.map(Path::to_owned).unwrap_or_else(|| {
        home.join("app-server-control")
            .join("app-server-control.sock")
    });
    Ok(RelayDestination {
        mode: if queue {
            RelayMode::Queue
        } else {
            RelayMode::Direct
        },
        target: target.thread.clone(),
        codex_home: Some(fs::canonicalize(home)?),
        rollout: Some(fs::canonicalize(&target.rollout)?),
        socket: Some(socket),
        #[cfg(windows)]
        socket_explicit,
        opencode_url: None,
    })
}

pub(super) fn deliver(
    claim: &RelayClaim,
    messages: &[Value],
    text: &str,
    limit: Duration,
    authorize: impl Fn() -> Result<bool>,
) -> (Outcome, Option<anyhow::Error>) {
    deliver_with_connect(claim, messages, text, limit, authorize, Client::connect)
}

fn deliver_with_connect(
    claim: &RelayClaim,
    messages: &[Value],
    text: &str,
    limit: Duration,
    authorize: impl Fn() -> Result<bool>,
    connect: impl Fn(&RelayDestination, Instant) -> Result<Client>,
) -> (Outcome, Option<anyhow::Error>) {
    let ids: Vec<_> = messages
        .iter()
        .map(|m| m["messageId"].as_str().unwrap())
        .collect();
    let thread = &claim.destination.target;
    let deadline = end_at(limit);
    let mut crossed_boundary = false;
    let outcome = (|| -> Result<Outcome> {
        let mut client = connect(&claim.destination, deadline)?;
        let mut turn_id = None;
        let mut reconnected = false;
        for attempt in 0..2 {
            let Some(action) = client.action(&claim.destination, deadline)? else {
                return Ok(Outcome::Deferred);
            };
            if !authorize()? {
                return Ok(Outcome::Deferred);
            }
            let now = Instant::now();
            let left = deadline.saturating_duration_since(now);
            ensure!(!left.is_zero(), "delivery window expired before submission");
            crossed_boundary = true;
            client.watch(thread, action.expected());
            match client.submit(&action, claim, text, now + (left / 2).min(RPC_TIMEOUT)) {
                Submission::Accepted(id) => {
                    eprintln!(
                        "router relay: Codex {} accepted {ids:?} for thread {thread} turn {id}",
                        action.method()
                    );
                    turn_id = Some(id);
                    break;
                }
                Submission::TurnChanged if attempt == 0 => {
                    crossed_boundary = false;
                    eprintln!("router relay: Codex active turn changed for thread {thread}; checking once more");
                }
                Submission::TurnChanged => {
                    crossed_boundary = false;
                    bail!("Codex active turn changed again before submission");
                }
                Submission::Refused(reason) => {
                    crossed_boundary = false;
                    bail!(
                        "Codex {} refused before submission: {reason}",
                        action.method()
                    );
                }
                Submission::Unconfirmed(error) => {
                    turn_id = action.expected().map(str::to_owned);
                    eprintln!("router relay: Codex {} acceptance unconfirmed for thread {thread} {ids:?}: {error:#}", action.method());
                    // A partially written WebSocket frame can remain buffered.
                    // Drop it before issuing any read-only requests.
                    drop(client);
                    client = connect(&claim.destination, deadline)?;
                    client.verify(&claim.destination, deadline)?;
                    reconnected = true;
                    break;
                }
            }
        }

        client.watch(thread, turn_id.as_deref());
        loop {
            match client.readback(claim, turn_id.as_deref(), deadline) {
                Ok(Some(found)) => {
                    eprintln!(
                        "router relay: Codex read back {ids:?} in thread {thread} turn {found}"
                    );
                    return Ok(Outcome::Delivered);
                }
                Ok(None) => (),
                Err(error) if !reconnected && Instant::now() < deadline => {
                    eprintln!("router relay: Codex readback interrupted for {ids:?}: {error:#}; reconnecting for history");
                    reconnected = true;
                    client = connect(&claim.destination, deadline)?;
                    client.verify(&claim.destination, deadline)?;
                    client.watch(thread, turn_id.as_deref());
                }
                Err(error) => return Err(error).context("read back submitted input"),
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !left.is_zero(),
                "user message was not visible before the deadline"
            );
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    })();

    match outcome {
        Ok(outcome) => (outcome, None),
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
                Some(error.context(format!("Codex thread {thread} {ids:?}: {status}"))),
            )
        }
    }
}

pub(super) fn reconcile(claim: &RelayClaim, budget: Duration) -> Result<bool> {
    let deadline = end_at(budget.min(RPC_TIMEOUT));
    #[cfg(windows)]
    if claim.destination.mode == RelayMode::Queue && codex::queue_received(claim)? {
        return Ok(true);
    }
    let mut client = Client::connect(&claim.destination, deadline)?;
    client.verify(&claim.destination, deadline)?;
    Ok(client.readback(claim, None, deadline)?.is_some())
}

fn end_at(duration: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(duration).unwrap_or(now + RPC_TIMEOUT)
}

fn same_path(remote: &Value, local: Option<&Path>) -> bool {
    local
        .zip(remote.as_str().and_then(|path| fs::canonicalize(path).ok()))
        .is_some_and(|(local, remote)| local == remote)
}

enum Action {
    Start,
    Steer(String),
}

impl Action {
    fn method(&self) -> &'static str {
        match self {
            Self::Start => "turn/start",
            Self::Steer(_) => "turn/steer",
        }
    }

    fn expected(&self) -> Option<&str> {
        match self {
            Self::Start => None,
            Self::Steer(id) => Some(id),
        }
    }

    fn accepted_turn<'a>(&self, result: &'a Value) -> Option<&'a str> {
        match self {
            Self::Start => result["turn"]["id"].as_str().filter(|id| !id.is_empty()),
            Self::Steer(expected) => result["turnId"].as_str().filter(|id| *id == expected),
        }
    }
}

enum Submission {
    Accepted(String),
    TurnChanged,
    Refused(&'static str),
    Unconfirmed(anyhow::Error),
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Value,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "app-server rejected the RPC with code {}", self.code)
    }
}

impl std::error::Error for RpcError {}

struct Client {
    socket: Connection,
    id: u64,
    pinned_refusals: bool,
    legacy_history: bool,
    watch: Option<(String, String)>,
}

impl Client {
    fn connect(destination: &RelayDestination, deadline: Instant) -> Result<Self> {
        destination.validate()?;
        let socket = destination
            .socket
            .as_deref()
            .context("missing original Codex control socket")?;
        let mut client = Self {
            socket: Connection::connect(
                socket,
                deadline.min(end_at(RPC_TIMEOUT)),
                #[cfg(windows)]
                destination.socket_explicit,
            )?,
            id: 0,
            pinned_refusals: false,
            legacy_history: false,
            watch: None,
        };
        let initialized = client.request(
            "initialize",
            json!({
                "clientInfo":{"name":"wfc","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true}
            }),
            deadline,
        )?;
        ensure!(
            same_path(&initialized["codexHome"], destination.codex_home.as_deref()),
            "app-server Codex home mismatch"
        );
        // The pre-submission diagnostics below come from the pinned server's
        // ingress handler and turn processor. Other versions require evidence.
        client.pinned_refusals = initialized["userAgent"]
            .as_str()
            .and_then(|agent| agent.split_whitespace().next())
            == Some("wfc/0.172.0");
        client.socket.write(&json!({"method":"initialized"}))?;
        Ok(client)
    }

    fn verify(&mut self, dest: &RelayDestination, deadline: Instant) -> Result<Value> {
        let snapshot = self.thread(&dest.target, false, deadline)?;
        ensure!(
            same_path(&snapshot["path"], dest.rollout.as_deref()),
            "app-server rollout identity mismatch"
        );
        Ok(snapshot)
    }

    fn action(&mut self, dest: &RelayDestination, deadline: Instant) -> Result<Option<Action>> {
        let snapshot = self.verify(dest, deadline)?;
        match snapshot["status"]["type"].as_str() {
            Some("active") if cfg!(windows) => Ok(None),
            Some("active") => {
                let (turns, _) = self.turns(&dest.target, None, deadline)?;
                if let Some(turn) = turns.iter().find(|turn| turn["status"] == "inProgress") {
                    return turn["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(|id| Some(Action::Steer(id.to_owned())))
                        .context("active thread has no identifiable turn");
                }
                ensure!(
                    turns.iter().all(|turn| {
                        matches!(
                            turn["status"].as_str(),
                            Some("completed" | "interrupted" | "failed")
                        ) && turn["id"].as_str().is_some_and(|id| !id.is_empty())
                            && turn["items"].is_array()
                    }),
                    "invalid Codex turn history"
                );
                // The active turn can end between the two read-only requests.
                // Confirm idle on the same verified connection before starting a turn.
                let current = self.verify(dest, deadline)?;
                ensure!(
                    current["status"]["type"] == "idle",
                    "original thread is not idle and has no identifiable active turn"
                );
                Ok(Some(Action::Start))
            }
            Some("idle") => Ok(Some(Action::Start)),
            Some("notLoaded") => bail!("original thread is not loaded by this app-server"),
            _ => bail!("app-server did not report a deliverable thread status"),
        }
    }

    fn submit(
        &mut self,
        action: &Action,
        claim: &RelayClaim,
        text: &str,
        deadline: Instant,
    ) -> Submission {
        let thread = &claim.destination.target;
        let mut params = json!({
            "threadId":thread,
            "clientUserMessageId":claim.client_id,
            "input":[{"type":"text","text":text,"text_elements":[]}]
        });
        if let Some(expected) = action.expected() {
            params["expectedTurnId"] = json!(expected);
        }
        match self.request(action.method(), params, deadline) {
            Ok(result) => action
                .accepted_turn(&result)
                .map(|id| Submission::Accepted(id.to_owned()))
                .unwrap_or_else(|| {
                    Submission::Unconfirmed(anyhow::anyhow!("invalid acceptance response"))
                }),
            Err(error) => {
                if self.pinned_refusals {
                    if let Some(rpc) = error.downcast_ref::<RpcError>() {
                        if rpc.data.is_null()
                            && rpc.code == -32001
                            && rpc.message == "Server overloaded; retry later."
                        {
                            return Submission::Refused("server ingress overloaded");
                        }
                        if rpc.data.is_null()
                            && rpc.code == -32600
                            && rpc.message == format!("thread not found: {thread}")
                        {
                            return Submission::Refused("thread is no longer loaded");
                        }
                        if rpc.code == -32600
                            && rpc.message == "Server is draining; retry after reconnecting"
                            && rpc.data == json!({"reason": "serverShuttingDown"})
                        {
                            return Submission::Refused("server draining");
                        }
                        if let Some(expected) = action.expected() {
                            if rpc.data.is_null()
                                && rpc.code == -32600
                                && (rpc.message == "no active turn to steer"
                                    || rpc
                                        .message
                                        .strip_prefix(&format!(
                                            "expected active turn id `{expected}` but found `"
                                        ))
                                        .and_then(|rest| rest.strip_suffix('`'))
                                        .is_some_and(|actual| {
                                            uuid::Uuid::parse_str(actual).is_ok()
                                                && actual != expected
                                        }))
                            {
                                return Submission::TurnChanged;
                            }
                        }
                    }
                }
                Submission::Unconfirmed(error)
            }
        }
    }

    fn watch(&mut self, thread: &str, turn: Option<&str>) {
        self.watch = turn.map(|turn| (thread.to_owned(), turn.to_owned()));
    }

    fn observe(&mut self, packet: &Value) {
        let Some((thread, turn)) = &self.watch else {
            return;
        };
        let params = &packet["params"];
        if params["threadId"] != thread.as_str() {
            return;
        }
        let terminal = match packet["method"].as_str() {
            Some("turn/completed") => params["turn"]["id"] == turn.as_str(),
            Some("error") => params["turnId"] == turn.as_str() && params["willRetry"] == false,
            _ => false,
        };
        if terminal {
            eprintln!("router relay: Codex reported a terminal event for thread {thread} turn {turn}; checking history");
            self.watch = None;
        }
    }

    fn request(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value> {
        let result = (|| {
            self.socket.deadline(deadline.min(end_at(RPC_TIMEOUT)));
            self.id += 1;
            self.socket
                .write(&json!({"id":self.id,"method":method,"params":params}))?;
            loop {
                let mut packet = self.socket.read()?;
                if packet.get("method").is_some() {
                    if packet.get("id").is_none() {
                        self.observe(&packet);
                    }
                    continue;
                }
                if packet["id"].as_u64() != Some(self.id) {
                    continue;
                }
                ensure!(
                    packet.get("jsonrpc").is_none_or(|value| value == "2.0"),
                    "invalid app-server response version"
                );
                match (packet.get("result"), packet.get("error")) {
                    (Some(_), None) => return Ok(packet["result"].take()),
                    (None, Some(error)) => {
                        let code = error["code"]
                            .as_i64()
                            .context("missing app-server error code")?;
                        let message = error["message"]
                            .as_str()
                            .filter(|v| !v.is_empty())
                            .context("missing app-server error message")?
                            .to_owned();
                        return Err(RpcError {
                            code,
                            message,
                            data: error["data"].clone(),
                        }
                        .into());
                    }
                    _ => bail!("invalid app-server reply"),
                }
            }
        })();
        result.with_context(|| method.to_owned())
    }

    fn thread(&mut self, thread: &str, include_turns: bool, deadline: Instant) -> Result<Value> {
        let mut result = self.request(
            "thread/read",
            json!({
                "threadId":thread, "includeTurns":include_turns
            }),
            deadline,
        )?;
        ensure!(
            result["thread"]["id"] == thread,
            "thread/read returned a different thread"
        );
        Ok(result["thread"].take())
    }

    fn turns(
        &mut self,
        thread: &str,
        cursor: Option<&str>,
        deadline: Instant,
    ) -> Result<(Vec<Value>, Option<String>)> {
        if !self.legacy_history {
            match self.request(
                "thread/turns/list",
                json!({
                    "threadId":thread,"limit":3,"itemsView":"full","cursor":cursor
                }),
                deadline,
            ) {
                Ok(result) => return page(result),
                Err(error)
                    if cursor.is_none()
                        && error
                            .downcast_ref::<RpcError>()
                            .is_some_and(|error| error.code == -32601) =>
                {
                    self.legacy_history = true
                }
                Err(error) => return Err(error),
            }
        }
        let mut record = self.thread(thread, true, deadline)?;
        let turns = record["turns"]
            .as_array_mut()
            .context("invalid turn history")?;
        Ok((std::mem::take(turns), None))
    }

    fn readback(
        &mut self,
        claim: &RelayClaim,
        expected: Option<&str>,
        deadline: Instant,
    ) -> Result<Option<String>> {
        let thread = &claim.destination.target;
        let queue = claim.destination.mode == RelayMode::Queue;
        if queue {
            let mut cursor = None;
            // The native queue can hold 100 submissions. Page through it to
            // keep the response bounded even with large receipt batches.
            for _ in 0..10 {
                let Ok(result) = self.request(
                    "thread/queue/list",
                    json!({"threadId":thread,"limit":10,"cursor":cursor}),
                    deadline,
                ) else {
                    break;
                };
                let (rows, next) = page(result)?;
                if rows
                    .iter()
                    .any(|item| matches_text(&item["input"], &claim.payload_hash))
                {
                    return Ok(Some("native queue".into()));
                }
                cursor = next;
                if cursor.is_none() {
                    break;
                }
            }
        }
        let mut cursor = None;
        for _ in 0..4 {
            let (turns, next) = self.turns(thread, cursor.as_deref(), deadline)?;
            if let Some(found) = turns.iter().find_map(|turn| {
                let id = turn["id"].as_str()?;
                if expected.is_some_and(|expected| expected != id) {
                    return None;
                }
                turn["items"]
                    .as_array()?
                    .iter()
                    .any(|item| {
                        item["type"] == "userMessage"
                            && (queue || item["clientId"] == claim.client_id.as_str())
                            && matches_text(&item["content"], &claim.payload_hash)
                    })
                    .then(|| id.to_owned())
            }) {
                return Ok(Some(found));
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        Ok(None)
    }
}

fn page(mut result: Value) -> Result<(Vec<Value>, Option<String>)> {
    let cursor = match result.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) => Some(cursor.clone()),
        _ => bail!("invalid Codex page cursor"),
    };
    let data = result["data"]
        .as_array_mut()
        .context("invalid Codex page")?;
    Ok((std::mem::take(data), cursor))
}

fn matches_text(items: &Value, expected_hash: &str) -> bool {
    let Some([item]) = items.as_array().map(Vec::as_slice) else {
        return false;
    };
    item["type"] == "text"
        && item["text"]
            .as_str()
            .is_some_and(|text| body_hash(text) == expected_hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::messages::relay::{
        claim_batch, plan_batch,
        codex_socket::{authenticate_and_upgrade, WindowsPeer},
        scope_assignments, settle, Inbox, State,
    };
    use std::{
        cell::Cell,
        collections::HashSet,
        io::{self, Read, Write},
    };

    struct WriteSpy<'a>(&'a Cell<usize>);

    impl Read for WriteSpy<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("unexpected socket read"))
        }
    }

    impl Write for WriteSpy<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn windows_peer_refusals_leave_the_original_message_waiting_without_writes() -> Result<()> {
        let state = std::env::temp_dir().join(format!("wfc-relay-peer-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&state)?;
        let result = (|| -> Result<()> {
            let ledger = state.join("messages.json");
            fs::write(
                &ledger,
                serde_json::to_vec(&[json!({
                    "dispatch": "d-00000031", "round": 1, "attempt": "a-000000000031",
                    "role": "fixture", "scope": "fixture", "id": 1, "messageId": "m-original",
                    "state": "unsent", "statusVersion": 1, "report": "fixture report",
                })])?,
            )?;
            let destination = RelayDestination {
                mode: RelayMode::Direct,
                target: "fixture-thread".into(),
                codex_home: Some(state.clone()),
                rollout: Some(state.join("rollout.jsonl")),
                socket: Some(state.join("control.sock")),
                #[cfg(windows)]
                socket_explicit: false,
                opencode_url: None,
            };
            let assignments = scope_assignments(&state, Some("fixture"), None, || false)?
                .context("missing scope proof")?;
            let mut inbox = Inbox::open(&state)?;
            for (tokens, explicit, diagnostic) in [
                (Some((false, false, false)), true, "belongs to another user"),
                (Some((true, false, true)), true, "different elevation level"),
                (Some((true, true, true)), false, "requires a non-elevated"),
                (None, false, "SIO_AF_UNIX_GETPEERPID unavailable"),
            ] {
                let (batch, text, claim) = plan_batch(
                    &inbox,
                    Some("fixture"),
                    &assignments,
                    &destination,
                    &HashSet::new(),
                    16_384,
                    &mut HashSet::new(),
                    #[cfg(windows)]
                    false,
                )?
                .context("original receipt could not be claimed again")?;
                assert!(claim_batch(&mut inbox, &batch, &claim)?);
                assert_eq!(batch[0]["messageId"], "m-original");
                let writes = Cell::new(0);
                let (outcome, error) = deliver_with_connect(
                    &claim,
                    &batch,
                    &text,
                    Duration::from_secs(1),
                    || bail!("unexpected submission preflight"),
                    |_, _| {
                        authenticate_and_upgrade(WriteSpy(&writes), |_| {
                            let (same_user, current_elevated, peer_elevated) =
                                tokens.context("SIO_AF_UNIX_GETPEERPID unavailable")?;
                            WindowsPeer {
                                same_user,
                                current_elevated,
                                peer_elevated,
                            }
                            .verify(explicit)
                        })?;
                        bail!("unexpected successful WebSocket upgrade")
                    },
                );
                assert!(outcome == Outcome::Failed);
                assert_eq!(writes.get(), 0);
                let error = error.context("missing peer refusal")?;
                assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
                settle(&mut inbox, &batch, outcome)?;
                let rows: Vec<Value> = serde_json::from_slice(&fs::read(&ledger)?)?;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["messageId"], "m-original");
                assert_eq!(rows[0]["state"], "unsent");
                assert!(inbox.messages[0].delivery.state == State::Unsent);
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(state);
        result
    }
}
