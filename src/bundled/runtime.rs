use super::*;
use std::net::{TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::ExitStatus;
use store::{Preparation, StartupDecision};
use wire::{Wire, FRAME, LIMIT, PREAUTH};

pub fn guard(
    state: &Path,
    spec: &Value,
    store: Store,
    managed: Option<(PathBuf, Value)>,
) -> Result<()> {
    let guardian = store::identity(std::process::id())?;
    let (root, user_service) = match managed {
        Some((root, unit)) => (Ok(root), Some(unit)),
        None => (group::root(), None),
    };
    let group = match root
        .map_err(group::AllocationFailure::from)
        .and_then(|root| group::Group::create(&root))
    {
        Ok(group) => group,
        Err(failure) => {
            store.save_signed(
                "unstarted",
                json!({"reason":format!("{:#}",failure.diagnostic),"group_cleanup":failure.group_cleanup,"path":failure.path}),
            )?;
            bail!("delegation unavailable")
        }
    };
    // From group creation onwards every return passes through empty+remove.
    let mut actual = json!({"guardian":guardian, "containment":group.identity});
    if let Some(binding) = &user_service {
        actual["userService"] = binding.clone();
    }
    let mut cleanup_binding = CleanupBinding::NoProposal;
    let mut startup_cleanup = None;
    let outcome = (|| -> Result<&str> {
        store.save_signed("starting", actual.clone())?;
        let (reader, writer) = UnixStream::pair()?;
        let mut cmd = store::stage_cmd("--bundled-runtime", &store.run, spec, &store.token)?;
        cmd.arg(state).stdout(OwnedFd::from(writer));
        let mut child = match group.launch(&mut cmd) {
            Ok(child) => child,
            Err(_) => return Ok("unstarted"),
        };
        actual["service"] = store::identity(child.id())?;
        let mut boot = Wire::new(reader);
        let started = (|| -> Result<Option<ExitStatus>> {
            store.save_signed("starting", actual.clone())?;
            let boot_timeout = if spec["request"]["workstation"].is_object() {
                workstation::BOOT_TIMEOUT
            } else {
                TIMEOUT
            };
            let details = boot.read(LIMIT, Instant::now() + boot_timeout)?;
            let mut proposal = actual.clone();
            for key in ["kernel", "kernel_generation", "worker", "endpoint"] {
                proposal[key] = details
                    .get(key)
                    .context("incomplete runtime ready")?
                    .clone();
            }
            if user_service.is_some() {
                let publication = store.prepare_startup(&proposal);
                let next_abort = match publication {
                    Preparation::NotInstalled(error) => return Err(error),
                    Preparation::Installed => Some(Instant::now()),
                    Preparation::Existing | Preparation::Uncertain => None,
                };
                actual = proposal;
                let startup_deadline = Instant::now()
                    + super::user_service::startup_time_remaining(&spec["userService"])
                        .unwrap_or_default();
                return match watch_startup(
                    next_abort,
                    startup_deadline,
                    |next_abort| {
                        super::user_service::poll_startup(
                            &store,
                            &spec["userService"],
                            &actual,
                            next_abort,
                        )
                    },
                    || child.try_wait(),
                    || group.clean(),
                    Instant::now,
                    || thread::sleep(TICK),
                ) {
                    StartupWatch::Decided(decision) => {
                        cleanup_binding = CleanupBinding::Prepared(Some(decision));
                        ensure!(
                            decision == StartupDecision::Ready,
                            "bundled startup was cancelled before ready"
                        );
                        Ok(None)
                    }
                    StartupWatch::Exited {
                        status,
                        cleanup,
                        decision,
                    } => {
                        startup_cleanup = Some(cleanup);
                        cleanup_binding = CleanupBinding::Prepared(decision);
                        Ok(Some(status))
                    }
                };
            } else {
                actual = proposal;
                store.save_signed("ready", actual.clone())?;
            }
            Ok(None)
        })();
        let status = match started {
            Ok(Some(status)) => status,
            Ok(None) => child.wait()?,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(match status.code() {
            Some(0) => "closed",
            Some(10) => "exited",
            Some(11) => "closed",
            _ => "faulted",
        })
    })();
    let cleanup = startup_cleanup.unwrap_or_else(|| group.clean());
    if matches!(outcome, Ok("unstarted")) {
        store.save_signed(
            "unstarted",
            json!({"reason":"runtime did not start","path":group.identity["path"],
            "group_cleanup":if cleanup.is_ok() {"removed"} else {"unknown"}}),
        )?;
        cleanup?;
        return Ok(());
    }
    publish_cleanup(
        &store,
        &actual,
        outcome.unwrap_or("faulted"),
        cleanup_binding,
        cleanup,
    )
}

pub(super) enum CleanupBinding {
    NoProposal,
    Prepared(Option<StartupDecision>),
}

pub(super) fn publish_cleanup(
    store: &Store,
    identity: &Value,
    state: &str,
    binding: CleanupBinding,
    cleanup: Result<()>,
) -> Result<()> {
    cleanup?;
    let state = if let CleanupBinding::Prepared(known_decision) = binding {
        let decision = store.startup_decision(identity)?;
        ensure!(
            known_decision.is_none_or(|known| decision == Some(known)),
            "bundled startup decision could not be reverified for cleanup"
        );
        match decision {
            Some(StartupDecision::Aborted) => "startup-aborted",
            Some(StartupDecision::Ready) => state,
            None => bail!("bundled startup cleanup has no confirmed decision"),
        }
    } else {
        state
    };
    let mut proof = json!({"proves":"execution-empty","state":state,"identity":identity});
    if state == "exited" {
        if let Ok(outcome) = store.signed("natural-exit") {
            proof["childExit"] = outcome;
        }
    }
    store.save_signed("cleanup", proof)
}

pub(super) enum StartupWatch {
    Decided(StartupDecision),
    Exited {
        status: ExitStatus,
        cleanup: Result<()>,
        decision: Option<StartupDecision>,
    },
}

pub(super) fn watch_startup(
    mut next_abort: Option<Instant>,
    startup_deadline: Instant,
    mut poll: impl FnMut(&mut Option<Instant>) -> Result<Option<StartupDecision>>,
    mut try_wait: impl FnMut() -> io::Result<Option<ExitStatus>>,
    clean: impl FnOnce() -> Result<()>,
    mut now: impl FnMut() -> Instant,
    mut pause: impl FnMut(),
) -> StartupWatch {
    loop {
        if let Ok(Some(decision)) = poll(&mut next_abort) {
            return StartupWatch::Decided(decision);
        }
        if let Ok(Some(status)) = try_wait() {
            let cleanup = clean();
            // After successful cleanup, give any verified decision retry a
            // bounded chance to recover before service exit.
            let deadline = now().max(startup_deadline) + TIMEOUT;
            let mut decision = None;
            while cleanup.is_ok() && next_abort.is_some() && now() < deadline {
                if let Ok(Some(observed)) = poll(&mut next_abort) {
                    decision = Some(observed);
                    break;
                }
                if next_abort.is_some() {
                    pause();
                }
            }
            return StartupWatch::Exited {
                status,
                cleanup,
                decision,
            };
        }
        pause();
    }
}

struct Kernel {
    channel: Wire<UnixStream>,
    child: Child,
    generation: String,
    unit: String,
    nonce: Value,
}

impl Kernel {
    fn start(spec: &Value) -> Result<Self> {
        let (client, child_io) = UnixStream::pair()?;
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg("--kernel")
            .stdin(OwnedFd::from(child_io.try_clone()?))
            .stdout(OwnedFd::from(child_io))
            .stderr(Stdio::null());
        // The public dispatcher supplies the worker environment. Never inherit
        // the launcher's controller credentials into a terminal worker.
        cmd.env_clear();
        for name in ["HOME", "PATH", "LANG", "LC_ALL", "TMPDIR", "USER"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        if let Some(env) = spec["request"]["env"].as_object() {
            for (k, v) in env {
                cmd.env(k, v.as_str().context("environment values must be strings")?);
            }
        }
        let child = cmd.spawn()?;
        let mut channel = Wire::new(client);
        let hello = channel.read(4096, Instant::now() + TIMEOUT)?;
        ensure!(
            hello["event"] == "hello" && hello["protocol"] == 1,
            "kernel handshake"
        );
        Ok(Self {
            child,
            channel,
            generation: field(&hello, "generation")?.to_owned(),
            unit: field(&spec["ticket"], "unit")?.to_owned(),
            nonce: Value::Null,
        })
    }

    fn call(&mut self, op: &str, mut request: Value) -> Result<Value> {
        let id = fresh();
        request["op"] = json!(op);
        request["generation"] = json!(self.generation);
        request["unit"] = json!(self.unit);
        request["nonce"] = self.nonce.clone();
        request["id"] = json!(id);
        let end = Instant::now() + TIMEOUT;
        self.channel.write(&request, end)?;
        let answer = self.channel.read(LIMIT, end)?;
        ensure!(
            answer["generation"] == self.generation && answer["id"] == id,
            "kernel response identity"
        );
        Ok(answer)
    }
}

fn receive(socket: &mut Wire<TcpStream>, token: &str) -> Result<Value> {
    let end = Instant::now() + PREAUTH;
    let hello = socket.read(256, end)?;
    let client = field(&hello, "challenge")?;
    ensure!(uuid::Uuid::parse_str(client).is_ok(), "challenge");
    let challenge = fresh();
    let proof = store::sign(token, format!("server:{client}:{challenge}").as_bytes());
    socket.write(&json!({"challenge":challenge,"proof":proof}), end)?;
    let auth = socket.read(256, end)?;
    store::verify(
        token,
        format!("client:{client}:{challenge}").as_bytes(),
        field(&auth, "proof")?,
    )?;
    socket.read(LIMIT, Instant::now() + FRAME)
}

// None means the grant was revoked before any kernel operation or sequence
// change. The caller records the revocation and exits as for expired grants.
fn terminal_frame(
    op: &str,
    req: &Value,
    last_input: &mut u64,
    check_write: impl FnOnce() -> Result<()>,
    call: impl FnOnce(&str, Value) -> Result<Value>,
) -> Result<Option<Value>> {
    if matches!(op, "input" | "resize") && check_write().is_err() {
        return Ok(None);
    }
    let (kernel_op, data) = match op {
        "input" => {
            // Reserve before touching the PTY. A lost acknowledgement never replays bytes.
            *last_input += 1;
            ("input", json!({"text":req["text"],"ifViewport":req["ifViewport"]}))
        }
        "resize" => ("resize", json!({"cols":req["cols"],"rows":req["rows"]})),
        _ => ("read", json!({"styled":req["styled"] == true})),
    };
    let answer = call(kernel_op, data)?;
    let reply = if op == "input" && answer["ok"] == true
        && answer["result"]["written"] == false
        && answer["result"]["viewport_changed"] == true
    {
        *last_input -= 1;
        json!({"result":"refused","category":"viewport_changed","last_input":last_input})
    } else if answer["ok"] == true {
        json!({"result":"accepted","data":answer["result"],"last_input":last_input})
    } else if op == "input" {
        json!({"result":"uncertain"})
    } else {
        json!({"result":"refused"})
    };
    Ok(Some(reply))
}

pub fn serve(state: &Path, spec: &Value, store: Store) -> Result<u8> {
    if spec["userService"].is_object() {
        user_service::startup_live(&spec["userService"])?;
    }
    let mut scoped_spec = None;
    let mut callback = None;
    let mut scope_grant = None;
    let store = std::sync::Arc::new(store);
    if let Some(binding) = spec["request"].get("workstation") {
        let grant: crate::workflow::workstation::Grant = serde_json::from_value(binding.clone())?;
        let mut scoped = spec.clone();
        let request = &mut scoped["request"];
        request["env"][workstation::STAGE_SECRET] = json!(fresh());
        let (socket, listener) = match workstation::Callback::start(state, store.clone(), request, grant.clone()) {
            Ok(binding) => binding,
            Err(error) => {
                store.save_signed("codex-unstarted", json!({"phase":"callback_unavailable"}))?;
                return Err(error);
            }
        };
        let mut argv = vec![
            "/proc/self/exe".to_owned(),
            "--workstation-isolate".to_owned(), serde_json::to_string(&grant)?,
            serde_json::to_string(&request["workstationTask"])?,
            socket.into_os_string().into_string().map_err(|_| anyhow::anyhow!("invalid callback socket path"))?,
        ];
        for arg in request["argv"].as_array().context("missing Codex arguments")?.iter().skip(1) {
            argv.push(arg.as_str().context("invalid Codex argument")?.to_owned());
        }
        request["argv"] = json!(argv);
        workstation::scoped_environment(request["env"].as_object_mut().context("missing scoped environment")?);
        scoped_spec = Some(scoped);
        callback = Some(listener);
        scope_grant = Some(grant);
    }
    let spec = scoped_spec.as_ref().unwrap_or(spec);
    let mut kernel = Kernel::start(spec)?;
    let spawn = &spec["request"];
    // Only argv/cwd belong on the kernel wire.
    let result = kernel.call(
        "spawn",
        json!({"argv":spawn["argv"],"cwd":spawn["cwd"],"cols":120,"rows":40}),
    )?;
    ensure!(result["ok"] == true, "kernel spawn failed");
    kernel.nonce = json!(field(&result["result"], "nonce")?);
    let pid = u32::try_from(result["result"]["pid"].as_u64().context("worker pid")?)?;
    // A short-lived worker remains a child/zombie until the first kernel read.
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    if let Some(callback) = &callback {
        callback.wait_for_stage(&store)?;
    }
    let details = json!({"kernel":store::identity(kernel.child.id())?,"kernel_generation":kernel.generation,
        "worker":store::identity(pid)?, "endpoint":listener.local_addr()?.port()});
    writeln!(io::stdout().lock(), "{details}")?;
    let mut next_poll = Instant::now();
    let mut next_authorization = Instant::now();
    let mut last_input = 0u64;
    loop {
        if let Some(grant) = &scope_grant {
            if Instant::now() >= next_authorization {
                if grant.check_live_owner(state).is_err() {
                    store.save_signed("workstation-revoked", json!({"reason":"authorization_no_longer_current"}))?;
                    return Ok(11);
                }
                next_authorization = Instant::now() + Duration::from_millis(500);
            }
        }
        if Instant::now() >= next_poll {
            let view = kernel.call("read", json!({}))?;
            ensure!(
                view["ok"] == true && view["result"]["read_error"].is_null(),
                "terminal observation failed"
            );
            let exit = &view["result"]["exit"];
            if !exit.is_null() {
                // The kernel uses a display code for signalled children. Keep the
                // native signal distinct from a program returning that code.
                let outcome = if exit["signal"].is_null() {
                    json!({"exit_code":exit["code"], "signal":null})
                } else {
                    json!({"exit_code":null, "signal":exit["signal_number"]})
                };
                store.save_signed("natural-exit", outcome)?;
                return Ok(10);
            }
            next_poll = Instant::now() + Duration::from_millis(200);
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(TICK);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let mut socket = Wire::new(stream);
        let Ok(req) = receive(&mut socket, &store.token) else {
            continue;
        };
        let op = req["op"].as_str().unwrap_or("");
        let owned = req["ticket"] == store.ticket
            && req["id"]
                .as_str()
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok());
        let mut reply = if !owned {
            json!({"result":"refused"})
        } else {
            match op {
                "close" => json!({"result":"accepted"}),
                "input"
                    if last_input.checked_add(1) != req["seq"].as_u64()
                        || req["seq"].as_u64().is_none()
                        || !req["text"].is_string() =>
                {
                    json!({"result":"refused"})
                }
                "input" | "read" | "inspect" | "resize" => {
                    let reply = terminal_frame(
                        op,
                        &req,
                        &mut last_input,
                        || match &scope_grant {
                            Some(grant) => grant.check_live_owner(state),
                            None => Ok(()),
                        },
                        |kernel_op, data| kernel.call(kernel_op, data),
                    )?;
                    let Some(reply) = reply else {
                        store.save_signed("workstation-revoked", json!({"reason":"authorization_no_longer_current"}))?;
                        return Ok(11);
                    };
                    reply
                }
                _ => json!({"result":"refused"}),
            }
        };
        reply["id"] = req["id"].clone();
        reply["ticket"] = store.ticket.clone();
        let _ = socket.write(&reply, Instant::now() + FRAME);
        if owned && op == "close" {
            return Ok(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_terminal_frames_do_not_touch_the_viewport_or_input() -> Result<()> {
        let text = "[router] Answer: a wrapped reply. ".repeat(4);
        let paste = json!({"text":format!("\x1b[200~{text}\x1b[201~")});
        let wide = json!({"cols":140,"rows":22});
        let enter = json!({"text":"\r","ifViewport":{"output":3,"resize":1}});
        let restore = json!({"cols":64,"rows":22});
        let frames = [("input", &paste), ("resize", &wide), ("input", &enter), ("resize", &restore)];

        for revoked_at in 0..=frames.len() {
            let mut sequence = 0;
            let mut input = Vec::new();
            let mut viewport = (64, 22);
            for (index, (op, data)) in frames.iter().enumerate() {
                let before = (sequence, input.len(), viewport);
                let answer = terminal_frame(
                    op, data, &mut sequence,
                    || {
                        ensure!(index != revoked_at, "fixture workstation grant was revoked");
                        Ok(())
                    },
                    |operation, data| {
                        assert_eq!(operation, *op);
                        match operation {
                            "input" => {
                                input.push(data["text"].as_str().context("fixture input text")?.to_owned());
                                assert_eq!(data["ifViewport"], frames[index].1["ifViewport"]);
                            }
                            "resize" => {
                                viewport = (data["cols"].as_u64().unwrap(), data["rows"].as_u64().unwrap());
                            }
                            _ => unreachable!("unexpected fixture operation"),
                        }
                        Ok(json!({"ok":true,"result":{"written":true}}))
                    },
                )?;
                if index == revoked_at {
                    assert!(answer.is_none());
                    assert_eq!((sequence, input.len(), viewport), before);
                    break;
                }
                assert_eq!(answer.unwrap()["result"], "accepted");
            }
            if revoked_at == frames.len() {
                assert_eq!(sequence, 2);
                assert_eq!(input, [paste["text"].as_str().unwrap(), "\r"]);
                assert_eq!(viewport, (64, 22));
            }
        }
        Ok(())
    }
}
