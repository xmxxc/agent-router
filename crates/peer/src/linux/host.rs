use super::*;
pub(super) fn control(db: &Connection, a: &[&str]) -> Result<serde_json::Value> {
    match a {
        ["collect", name, event] => collect(db, name, event),
        ["audit", name] => {
            let mut q=db.prepare("select at,event,stage,evidence from audit where peer=? order by rowid desc limit 200")?;
            let rows=q.query_map([name],|r|Ok(json!({"at":r.get::<_,i64>(0)?,"event":r.get::<_,String>(1)?,"stage":r.get::<_,String>(2)?,"evidence":r.get::<_,String>(3)?})))?;
            Ok(json!(rows.collect::<rusqlite::Result<Vec<_>>>()?))
        }
        ["resolve", name, event, "not-sent", digest, evidence] => {
            let e = lookup(db, name, false, event)?;
            allowed(db, name, &e)?;
            ensure!(hash(encode(&e)?) == **digest, "digest");
            let proof = file(evidence)?;
            ensure!(!proof.trim().is_empty(), "evidence");
            ensure!(db.execute("update events set state='denied' where peer=? and outbound=0 and event=? and state='uncertain'",params![name,event])?==1,"not_uncertain");
            // Retire this event. Never replay an external action on an operator assertion.
            audit(
                db,
                name,
                event,
                "operator_not_sent",
                &format!("uid-{}-{}", unsafe { libc::geteuid() }, hash(proof)),
            )?;
            Ok(json!("denied"))
        }
        ["dispatch", name, request, scope, task] => {
            let scope: Scope = serde_json::from_str(&file(scope)?)?;
            let task = file(task)?;
            let binding = hash(encode(&(
                device(db)?.card.node,
                peer(db, name)?.node,
                request,
            ))?);
            Ok(json!(queue(
                db,
                name,
                request.to_string(),
                binding,
                scope,
                None,
                Action::Dispatch {
                    digest: hash(&task),
                    task
                }
            )?))
        }
        ["ack" | "reply" | "close" | "query", name, event, ..] => {
            let e = lookup(db, name, false, event)?;
            let action = match (a[0], e.action) {
                (
                    "ack",
                    Action::Done { message, .. }
                    | Action::Fault { message, .. }
                    | Action::Ask { message, .. },
                ) => Action::Ack { message },
                ("reply", Action::Ask { message, .. }) => Action::Reply {
                    message,
                    answer: file(a.get(3).context("answer_file")?)?,
                },
                ("close", Action::Accepted) => Action::Close,
                ("query", Action::Accepted) => Action::Status,
                _ => bail!("invalid_action"),
            };
            Ok(json!(queue(
                db,
                name,
                hash(encode(&(a[0], event))?),
                e.binding,
                e.scope,
                e.job,
                action
            )?))
        }
        _ => bail!("usage"),
    }
}
use serde_json::Value;
use std::process::{Command, Stdio};

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().context("host_schema")
}
fn local(args: &[&str]) -> Result<Value> {
    let result = Command::new(env::current_exe()?)
        .env_remove("WFC_PEER_HOME")
        .env_remove("WFC_PEER_ALIAS")
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        result.status.success() || (args[0] == "wait" && result.status.code() == Some(3)),
        "host_refused_or_uncertain"
    );
    Ok(serde_json::from_slice(&result.stdout)?)
}
fn state() -> Result<PathBuf> {
    let dir = PathBuf::from(env::var_os("WFC_STATE").context("private_controller_state")?);
    ensure!(
        dir.is_absolute() && dir.canonicalize()? == dir,
        "controller_state"
    );
    Ok(dir)
}
fn publish(path: &Path, body: &str) -> Result<()> {
    let dir = path.parent().context("directory")?;
    ensure!(
        dir.is_absolute() && dir.canonicalize()? == dir,
        "path_escape"
    );
    let m = dir.metadata()?;
    ensure!(
        m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
        "directory_permissions"
    );
    let tmp = dir.join(format!(".{}", id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        fs::hard_link(&tmp, path).context("report_conflict")?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_file(tmp);
    result
}
fn dispatch(e: &Event, task: &str) -> Result<Job> {
    let path =
        PathBuf::from(env::var_os("WFC_WORKSTATION_CONFIG").context("workstation_required")?);
    ensure!(
        path.is_absolute()
            && path.canonicalize()? == path
            && path.file_name() == Some(std::ffi::OsStr::new(".wfc-policy.json")),
        "policy_path"
    );
    let policy: Value = serde_json::from_str(&file(&path)?)?;
    ensure!(
        Path::new(text(&policy, "controllerState")?) == state()?,
        "controller_state"
    );
    let s = &e.scope;
    let seat = policy["seats"]
        .as_array()
        .context("policy")?
        .iter()
        .find(|seat| seat["id"] == s.seat && seat["scope"] == s.scope && seat["role"] == s.role)
        .context("seat")?;
    ensure!(
        seat["expiresAt"].as_i64().is_some_and(|t| t > now()),
        "seat_expired"
    );
    let base = path.parent().unwrap().join(&s.seat);
    ensure!(
        base.join("tasks") == Path::new(text(seat, "tasks")?)
            && base.join("reports") == Path::new(text(seat, "reports")?),
        "seat_paths"
    );
    let filename = format!("{}.md", hash(&e.event));
    let input = base.join("tasks").join(&filename);
    let report = base.join("reports").join(filename);
    publish(&input, task)?;
    let r = local(&[
        "dispatch",
        "--host",
        "codex",
        "--backend",
        "bundled",
        "--scope",
        &s.scope,
        "--role",
        &s.role,
        "--cwd",
        text(seat, "cwd")?,
        "--task",
        input.to_str().context("task")?,
        "--report",
        report.to_str().context("report")?,
    ])?;
    ensure!(r["result"] == "accepted", "uncertain");
    Ok(Job {
        dispatch: text(&r, "dispatch")?.into(),
        attempt: text(&r, "attempt")?.into(),
        round: serde_json::from_value(r["round"].clone())?,
    })
}
fn status(j: &Job) -> Result<Value> {
    let r = local(&["status", "--dispatch", &j.dispatch])?;
    let row = &r["dispatches"][0];
    ensure!(
        row["dispatch"] == j.dispatch && row["attempt"] == j.attempt && row["round"] == j.round,
        "stale_attempt"
    );
    Ok(row.clone())
}
fn outcome(row: &Value) -> (Option<i32>, Option<i32>) {
    let n = |field: &str| {
        row["worker"][field]
            .as_i64()
            .and_then(|v| v.try_into().ok())
    };
    (n("exit_code"), n("signal"))
}
fn message_arg(m: &MessageId) -> String {
    match m {
        MessageId::Text(s) => s.clone(),
        MessageId::Number(n) => n.to_string(),
    }
}
fn execute(e: &Event) -> Result<(Option<Job>, Option<Action>, &'static str)> {
    use Action::*;
    if let Dispatch { task, .. } = &e.action {
        return Ok((Some(dispatch(e, task)?), Some(Accepted), "running"));
    }
    if let Done { report, .. } = &e.action {
        publish(&root()?.join(format!("{}.md", hash(&e.binding))), report)?;
        return Ok((None, None, "saved"));
    }
    let j = e.job.as_ref().context("missing_job")?;
    let row = status(j)?;
    ensure!(
        row["scope"] == e.scope.scope && row["role"] == e.scope.role,
        "stale_assignment"
    );
    let action = match &e.action {
        Ack { message } => {
            let result = local(&["ack", &message_arg(message)])?;
            ensure!(result["state"] == "processed", "uncertain");
            Some(Processed {
                message: message.clone(),
            })
        }
        Reply { message, answer } => {
            // The wire keeps the original stable messageId. Local WFC reply
            // accepts the numeric id of the exact question in this attempt.
            let question = row["messages"]
                .as_array()
                .context("messages")?
                .iter()
                .find(|m| {
                    m["type"] == "question"
                        && m["messageId"] == json!(message)
                        && m["dispatch"] == j.dispatch
                        && m["round"] == j.round
                        && m["attempt"] == j.attempt
                })
                .context("unknown_question")?;
            let number = question["id"].as_u64().context("question_number")?;
            ensure!(!answer.is_empty() && !answer.contains('\0'), "answer");
            let r = local(&["reply", "--", &number.to_string(), answer])?;
            ensure!(r["replied"] == number, "input_uncertain");
            None
        }
        Close => {
            let r = local(&["close", &j.dispatch])?;
            ensure!(r["result"] == "completed", "cleanup_pending");
            Some(Closed)
        }
        Status | Reconcile => {
            let (exit, signal) = outcome(&row);
            Some(State { exit, signal })
        }
        _ => bail!("not_executable"),
    };
    Ok((e.job.clone(), action, "applied"))
}
fn allowed(db: &Connection, name: &str, e: &Event) -> Result<()> {
    e.check(&peer(db, name)?, &device(db)?.card, now())?;
    if matches!(e.action, Action::Done { .. }) {
        return Ok(());
    }
    let g = grant(db, name)?;
    check_origin(db, name, &e.binding)?;
    ensure!(g.scope == e.scope, "stale_policy");
    if !matches!(e.action, Action::Dispatch { .. }) {
        authorize(db, name, e)?
    }
    Ok(())
}
pub(super) fn process(db: &mut Connection, name: &str, event: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let e = lookup(&tx, name, false, event)?;
    ensure!(
        matches!(
            e.action,
            Action::Dispatch { .. }
                | Action::Done { .. }
                | Action::Reply { .. }
                | Action::Ack { .. }
                | Action::Close
                | Action::Status
                | Action::Reconcile
        ),
        "not_executable"
    );
    if matches!(e.action, Action::Dispatch { .. }) {
        tx.execute(
            "insert into origins values(?,?,?)",
            params![name, e.binding, origin()?],
        )?;
    }
    allowed(&tx, name, &e)?;
    ensure!(tx.execute("update events set state='uncertain' where peer=? and outbound=0 and event=? and state='ready'",params![name,event])?==1,"already_claimed");
    audit(&tx, name, event, "intent", &hash(encode(&e)?))?;
    tx.commit()?;
    allowed(db, name, &e)?;
    let (job, answer, stage) = execute(&e)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    allowed(&tx, name, &e)?;
    if let Some(a) = answer {
        if matches!(a, Action::Closed) {
            tx.execute("update events set state='closed' where peer=? and binding=? and outbound=0 and state='running'",params![name,e.binding])?;
        }
        queue(
            &tx,
            name,
            hash(encode(&(event, "response"))?),
            e.binding,
            e.scope,
            job,
            a,
        )?;
    }
    tx.execute(
        "update events set state=? where peer=? and outbound=0 and event=?",
        params![stage, name, event],
    )?;
    audit(&tx, name, event, stage, "")?;
    tx.commit()?;
    Ok(())
}
pub(super) fn collect(db: &Connection, name: &str, event: &str) -> Result<Value> {
    let e = lookup(db, name, true, event)?;
    ensure!(
        matches!(e.action, Action::Accepted) && grant(db, name)?.scope == e.scope,
        "binding"
    );
    e.check(&device(db)?.card, &peer(db, name)?, now())?;
    check_origin(db, name, &e.binding)?;
    let j = e.job.as_ref().context("job")?;
    // Claim only this worker's messages in WFC. A crash after wait is
    // recoverable: status still exposes the exact received message and snapshot.
    status(j)?;
    local(&[
        "wait",
        "--dispatch",
        &j.dispatch,
        "--scope",
        &e.scope.scope,
        "--timeout",
        "0",
    ])?;
    let row = status(j)?;
    let (exit, signal) = outcome(&row);
    let mut ids = vec![];
    if row["worker"]["state"] == "running" {
        queue(
            db,
            name,
            hash(encode(&(event, "started"))?),
            e.binding.clone(),
            e.scope.clone(),
            e.job.clone(),
            Action::Started,
        )?;
    }
    for msg in row["messages"].as_array().context("messages")? {
        if msg["attempt"] != j.attempt
            || msg["round"] != j.round
            || msg["scope"] != e.scope.scope
            || msg["dispatch"] != j.dispatch
        {
            continue;
        }
        let message: MessageId = serde_json::from_value(msg["messageId"].clone())?;
        let request = hash(encode(&(event, &message))?);
        if let Some(existing) = db
            .query_row(
                "select event from events where peer=? and outbound=1 and request=?",
                params![name, request],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            ids.push(existing);
            continue;
        }
        let action = match msg["type"].as_str() {
            Some("done") => {
                let snap = &msg["reportSnapshot"];
                let sha = text(snap, "sha256")?;
                ensure!(
                    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                    "snapshot_digest"
                );
                let path = state()?
                    .join("workstation-reports")
                    .join(format!("{}-{}-{}.md", j.dispatch, j.attempt, sha));
                ensure!(
                    Path::new(text(snap, "path")?) == path && path.canonicalize()? == path,
                    "snapshot_path"
                );
                let report = file(path)?;
                ensure!(
                    hash(&report) == sha && snap["bytes"] == report.len(),
                    "snapshot_digest"
                );
                Action::Done {
                    message,
                    size: report.len() as u32,
                    digest: sha.into(),
                    report,
                    exit,
                    signal,
                }
            }
            _ if msg["fault"]["category"].is_string() => Action::Fault {
                message,
                code: text(&msg["fault"], "category")?.into(),
                exit,
                signal,
            },
            Some("question") => Action::Ask {
                message,
                question: text(msg, "question")?.into(),
            },
            _ => continue,
        };
        ids.push(queue(
            db,
            name,
            request,
            e.binding.clone(),
            e.scope.clone(),
            e.job.clone(),
            action,
        )?);
    }
    Ok(json!(ids))
}

fn origin() -> Result<String> {
    let path =
        PathBuf::from(env::var_os("WFC_WORKSTATION_CONFIG").context("workstation_required")?);
    let state = state()?;
    let meta = state.metadata()?;
    Ok(hash(encode(&(
        state,
        meta.dev(),
        meta.ino(),
        path.canonicalize()?,
        hash(file(path)?),
    ))?))
}
fn check_origin(db: &Connection, name: &str, binding: &str) -> Result<()> {
    let expected: String = db.query_row(
        "select digest from origins where peer=? and binding=?",
        params![name, binding],
        |r| r.get(0),
    )?;
    ensure!(origin()? == expected, "controller_or_policy_changed");
    Ok(())
}
// Run separately from the network service, under the local owner's authority.
pub(super) fn worker(db: &mut Connection, name: &str) -> Result<()> {
    origin()?;
    loop {
        let policy = grant(db, name)?;
        let action:Option<String>=db.query_row("select event from events where peer=? and outbound=0 and state='ready' and expires>? and json_extract(body,'$.scope.generation')=? and json_extract(body,'$.action.type') in ('dispatch','reply','ack','close','status','reconcile') order by seq limit 1",params![name,now(),policy.scope.generation],|r|r.get(0)).optional()?;
        if let Some(event) = action {
            process(db, name, &event)?;
        }
        let running:Option<String>=db.query_row("select a.event from events a join events d on a.peer=d.peer and a.binding=d.binding where a.peer=? and a.outbound=1 and d.outbound=0 and d.state='running' and json_extract(a.body,'$.action.type')='accepted' limit 1",[name],|r|r.get(0)).optional()?;
        if let Some(event) = running {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            collect(&tx, name, &event)?;
            tx.commit()?;
        }
        thread::sleep(Duration::from_secs(1))
    }
}
