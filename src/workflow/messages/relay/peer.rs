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
    let (thread, socket) = if bind {
        (args[3].clone(), args.get(4).map(std::path::PathBuf::from))
    } else {
        let saved = chat.target()?;
        ensure!(
            saved["owner"] == generation && saved["state"] == json!(state.canonicalize()?),
            "stale_binding"
        );
        let dest: RelayDestination = serde_json::from_value(saved["destination"].clone())?;
        (dest.target, dest.socket)
    };
    ensure!(
        socket.as_ref().is_none_or(|p| p.is_absolute()),
        "absolute_socket_required"
    );
    let dest = codex_direct::destination(&codex::controller(&thread)?, socket.as_deref(), false)?;
    let binding = json!({"state":state.canonicalize()?,"owner":generation,"destination":dest});
    if bind {
        return chat.register(&binding);
    }
    ensure!(chat.target()? == binding, "stale_binding");
    let _target = codex_backoff::Backoff::new(&state, &thread)?
        .try_ready(false)?
        .context("thread_busy")?;
    let text = format!("[router] Messages for the controller: {}",json!({"messages":[chat.notice]}));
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
        Some("observed") => return Ok(()),
        Some(_) => {
            ensure!(codex_direct::reconcile(&claim, limit)?, "readback_pending");
            chat.record("observed")?;
        }
        None => {
            chat.record("intent")?;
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
