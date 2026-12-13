//! Local-only handoff from a peer event into a managed controller scope.
use super::*;
use wfc_peer::Chat;
pub(crate) fn run(args: &[String]) -> Result<()> {
    let bind = args[0] == "bind";
    ensure!(
        if bind {
            (4..=5).contains(&args.len())
        } else {
            args.len() == 3
        },
        "peer bind NAME DISPATCH_EVENT THREAD [SOCKET] | wake NAME EVENT"
    );
    let chat = Chat::open(&args[1], &args[2], bind)?;
    let state = writable_state_dir()?;
    let scope = &chat.scope;
    let _order = transport_lock(&state, Some(scope))?.context("scope_busy")?;
    let owner = || -> Result<Value> {
        let owners = controller::Owners::read(&state)?;
        ensure!(
            owners.require(scope, controller::token(None).as_deref(), "peer")?,
            "managed_scope_required"
        );
        Ok(owners.public(scope)?.context("owner")?["generation"].clone())
    };
    let generation = owner()?;
    let (thread, socket, queue) = if bind {
        let queue = args.get(4).is_some_and(|s| s == "--queue");
        (
            args[3].clone(),
            args.get(4).filter(|_| !queue).map(std::path::PathBuf::from),
            queue,
        )
    } else {
        let saved = chat.target()?;
        ensure!(
            saved["owner"] == generation && saved["state"] == json!(state.canonicalize()?),
            "stale_binding"
        );
        let dest: RelayDestination = serde_json::from_value(saved["destination"].clone())?;
        (
            dest.target,
            dest.socket,
            matches!(dest.mode, RelayMode::Queue),
        )
    };
    ensure!(
        socket.as_ref().is_none_or(|p| p.is_absolute()),
        "absolute_socket_required"
    );
    let dest = codex_direct::destination(&codex::controller(&thread)?, socket.as_deref(), queue)?;
    let binding = json!({"state":state.canonicalize()?,"owner":generation,"destination":dest});
    if bind {
        return chat.register(&binding);
    }
    ensure!(chat.target()? == binding, "stale_binding");
    let _target = codex_backoff::Backoff::new(&state, &thread)?
        .try_ready(queue)?
        .context("thread_busy")?;
    let text = format!(
        "[router] Messages for the controller: {}",
        json!({"messages":[chat.notice]})
    );
    let claim = RelayClaim {
        destination: dest,
        scope: scope.clone(),
        client_id: format!("wfc:peer:{}", body_hash(&text)),
        payload_hash: body_hash(&text),
        version: 1,
        refused: false,
    };
    let limit = Duration::from_secs(12);
    match chat.stage()?.as_deref() {
        Some("observed" | "queue_readback") => return Ok(()),
        Some(_) => {
            ensure!(codex_direct::reconcile(&claim, limit)?, "readback_pending");
            if queue {
                chat.record("queue_readback")?
            } else {
                chat.record("observed")?
            }
        }
        None => {
            chat.record("intent")?;
            if queue {
                chat.check()?;
                ensure!(owner()? == generation, "stale_owner");
                match codex::queue(&thread, &[], &text, limit, _order.1.as_ref(), &_target)? {
                    Outcome::Delivered => {
                        chat.record("queued")?;
                        return Ok(());
                    }
                    Outcome::Uncertain => bail!("queue_uncertain"),
                    _ => {
                        chat.record("refused")?;
                        bail!("queue_refused")
                    }
                }
            }
            let (outcome, _) = codex_direct::deliver_with_connect(
                &claim,
                &[],
                &text,
                limit,
                || {
                    ensure!(owner()? == generation, "stale_owner");
                    chat.check()
                },
                || chat.record("submitted"),
                codex_direct::Client::connect,
            );
            match outcome {
                Outcome::Delivered => chat.record("observed")?,
                Outcome::Failed => {
                    chat.record("refused")?;
                    bail!("host_unavailable_use_wait")
                }
                _ => bail!("readback_pending"),
            }
        }
    }
    Ok(())
}

// A managed origin may issue follow-ups only from its current owner.
pub(crate) fn control(name: &str, event: &str) -> Result<()> {
    if let Some((scope, local)) = wfc_peer::bound_controller(name, event)? {
        let state = writable_state_dir()?;
        ensure!(
            local["state"] == json!(state.canonicalize()?),
            "wrong_controller_state"
        );
        let owners = controller::Owners::read(&state)?;
        ensure!(
            owners.require(&scope, controller::token(None).as_deref(), "peer")?,
            "managed_scope_required"
        );
        ensure!(
            owners.public(&scope)?.context("owner")?["generation"] == local["owner"],
            "stale_binding"
        );
    }
    Ok(())
}
