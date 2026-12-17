use super::*;

pub(crate) fn schema(db: &Connection) -> Result<()> {
    db.busy_timeout(std::time::Duration::from_secs(4))?;
    let v: i64 = db.query_row("pragma user_version", [], |r| r.get(0))?;
    ensure!((0..=2).contains(&v), "schema_version");
    if v == 1 {
        db.execute_batch("BEGIN IMMEDIATE;ALTER TABLE peers ADD COLUMN route_index INTEGER;PRAGMA user_version=2;COMMIT;")?;
    }
    db.execute_batch("PRAGMA synchronous=FULL;
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS device(singleton INTEGER PRIMARY KEY CHECK(singleton=1),data TEXT);
CREATE TABLE IF NOT EXISTS peers(alias TEXT PRIMARY KEY,node TEXT UNIQUE,card TEXT,revoked INTEGER DEFAULT 0,lease TEXT,grant_json TEXT,last_seen INTEGER,error TEXT,route_index INTEGER);
CREATE TABLE IF NOT EXISTS events(peer TEXT,outbound INTEGER,event TEXT,request TEXT,seq INTEGER,binding TEXT,body TEXT,state TEXT,expires INTEGER,receipt TEXT,last_try INTEGER DEFAULT 0,created INTEGER,PRIMARY KEY(peer,outbound,event), UNIQUE(peer,outbound,request),UNIQUE(peer,outbound,seq));
CREATE INDEX IF NOT EXISTS pending ON events(peer,outbound,state,last_try,seq);
CREATE TABLE IF NOT EXISTS origins(peer TEXT,binding TEXT,digest TEXT,PRIMARY KEY(peer,binding));
CREATE TABLE IF NOT EXISTS chats(peer text,binding text,local text,PRIMARY KEY(peer,binding));
CREATE TABLE IF NOT EXISTS deliveries(peer text,event text,stage text,PRIMARY KEY(peer,event));
CREATE TABLE IF NOT EXISTS hub(singleton INTEGER PRIMARY KEY CHECK(singleton=1),pair TEXT);
CREATE TABLE IF NOT EXISTS sealed(peer text,digest text,cipher text,PRIMARY KEY(peer,digest));
CREATE TABLE IF NOT EXISTS audit(at INTEGER,peer TEXT,event TEXT,stage TEXT,evidence TEXT);
PRAGMA user_version=2;COMMIT;")?;
    Ok(())
}
pub(crate) fn device(db: &Connection) -> Result<Device> {
    decode(
        &db.query_row::<String, _, _>("select data from device", [], |r| r.get(0))?
            .into_bytes(),
    )
}
pub(crate) fn peer(db: &Connection, name: &str) -> Result<Card> {
    let s: String = db
        .query_row(
            "select card from peers where alias=? and revoked=0",
            [name],
            |r| r.get(0),
        )
        .context("unpaired_or_revoked")?;
    decode(s.as_bytes())
}
pub(crate) fn audit(
    db: &Connection,
    name: &str,
    event: &str,
    stage: &str,
    evidence: &str,
) -> Result<()> {
    db.execute(
        "insert into audit values(?,?,?,?,?)",
        params![now(), name, event, stage, evidence],
    )?;
    Ok(())
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub scope: Scope,
    pub expires: i64,
    pub reply: bool,
    pub close: bool,
    pub ack: bool,
    pub status: bool,
}
pub(crate) fn grant(db: &Connection, name: &str) -> Result<Grant> {
    let s: String = db
        .query_row(
            "select grant_json from peers where alias=? and revoked=0",
            [name],
            |r| r.get(0),
        )
        .context("unauthorized")?;
    let g: Grant = decode(s.as_bytes())?;
    ensure!(
        g.expires > now() && g.expires <= now() + 86400,
        "grant_expired"
    );
    Ok(g)
}
pub(crate) fn lookup(db: &Connection, name: &str, out: bool, event: &str) -> Result<Event> {
    let s: String = db.query_row(
        "select body from events where peer=? and outbound=? and event=?",
        params![name, out, event],
        |r| r.get(0),
    )?;
    decode(s.as_bytes())
}
pub(crate) fn history(db: &Connection, name: &str, out: bool, binding: &str) -> Result<Vec<Event>> {
    let mut q=db.prepare("select body from events where peer=? and outbound=? and binding=? and state not in ('cancelled','denied','retired') order by seq")?;
    let rows = q.query_map(params![name, out, binding], |r| r.get::<_, String>(0))?;
    rows.map(|s| decode(s?.as_bytes())).collect()
}
pub(crate) fn authorize(db: &Connection, name: &str, e: &Event) -> Result<()> {
    use Action::*;
    match &e.action {
        Probe => return Ok(()),
        Dispatch { .. } | Reply { .. } | Ack { .. } | Close | Status | Reconcile => {
            let g = grant(db, name)?;
            ensure!(e.scope == g.scope, "forbidden_scope");
            if matches!(e.action, Dispatch { .. }) {
                ensure!(
                    e.binding == hash(encode(&(&e.from, &e.to, &e.request))?),
                    "wrong_binding"
                );
                ensure!(
                    history(db, name, false, &e.binding)?.is_empty(),
                    "binding_conflict"
                );
                let active:i64=db.query_row("select count(*) from events where peer=? and outbound=0 and state in ('ready','uncertain','running') and json_extract(body,'$.action.type')='dispatch'",[name],|r|r.get(0))?;
                ensure!(active == 0, "busy");
                return Ok(());
            }
            let h = history(db, name, true, &e.binding)?;
            ensure!(
                history(db, name, false, &e.binding)?
                    .iter()
                    .any(|a| matches!(a.action, Dispatch { .. }) && a.scope == e.scope),
                "unknown_request"
            );
            let related = |a: &Event| a.job == e.job && a.scope == e.scope;
            ensure!(
                h.iter().any(|a| related(a) && matches!(a.action, Accepted)),
                "unknown_job"
            );
            let permitted = match &e.action {
                Reply { message, .. } => {
                    g.reply
                        && h.iter().any(|a| {
                            related(a)
                                && matches!(&a.action, Ask { message: m, .. } if m == message)
                        })
                }
                Ack { message } => {
                    g.ack
                        && h.iter().any(|a| {
                            related(a)
                                && matches!(&a.action,
                        Done { message: m, .. } | Fault { message: m, .. } | Ask { message: m, .. }
                        if m == message)
                        })
                }
                Close => g.close,
                Status | Reconcile => g.status,
                _ => false,
            };
            ensure!(permitted, "forbidden_action")
        }
        _ => {
            let h = history(db, name, true, &e.binding)?;
            ensure!(
                h.iter().any(|a| a.scope == e.scope
                    && a.expires > now()
                    && matches!(a.action, Dispatch { .. })),
                "unknown_binding"
            );
            let prior = history(db, name, false, &e.binding)?;
            let accepted = prior.iter().find(|a| matches!(a.action, Accepted));
            match &e.action {
                Accepted => ensure!(accepted.is_none(), "conflict"),
                _ => ensure!(accepted.is_some_and(|a| a.job == e.job), "unknown_job"),
            }
            match &e.action {
                Processed { message } => {
                    ensure!(
                        h.iter()
                            .any(|a| a.job == e.job
                                && matches!(&a.action,Ack{message:m} if m==message)),
                        "unknown_ack"
                    )
                }
                Closed => ensure!(
                    h.iter()
                        .any(|a| a.job == e.job && matches!(a.action, Close)),
                    "unknown_close"
                ),
                _ => (),
            }
        }
    }
    Ok(())
}
fn insert(db: &Connection, name: &str, out: bool, e: &Event, state: &str) -> Result<()> {
    let body = encode(e)?;
    let (n,size):(i64,i64)=db.query_row("select count(*),coalesce(sum(length(cast(body as blob))),0) from events where peer=? and outbound=?",params![name,out],|r|Ok((r.get(0)?,r.get(1)?)))?;
    ensure!(
        body.len() <= 110000 && n < 4096 && size + body.len() as i64 <= 32 * 1024 * 1024,
        "quota"
    );
    db.execute("insert into events(peer,outbound,event,request,seq,binding,body,state,expires,created) values(?,?,?,?,?,?,?,?,?,?)",params![name,out,e.event,e.request,e.seq,e.binding,body,state,e.expires,now()])?;
    audit(db, name, &e.event, state, &hash(body))
}
// Caller holds BEGIN IMMEDIATE, including any associated local intent update.
pub(crate) fn queue(
    db: &Connection,
    name: &str,
    request: String,
    binding: String,
    scope: Scope,
    job: Option<Job>,
    action: Action,
) -> Result<String> {
    let me = device(db)?.card;
    let p = peer(db, name)?;
    let old: Option<String> = db
        .query_row(
            "select body from events where peer=? and outbound=1 and request=?",
            params![name, request],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(s) = old {
        let a: Event = decode(s.as_bytes())?;
        ensure!(
            a.binding == binding
                && a.scope == scope
                && a.job == job
                && encode(&a.action)? == encode(&action)?,
            "conflict"
        );
        return Ok(a.event);
    }
    let seq = db.query_row(
        "select coalesce(max(seq),0)+1 from events where peer=? and outbound=1",
        [name],
        |r| r.get(0),
    )?;
    let t = now();
    let e = Event {
        version: 1,
        from: me.node.clone(),
        to: p.node.clone(),
        sender: me.epoch,
        recipient: p.epoch,
        event: id(),
        request,
        binding,
        scope,
        job,
        seq,
        issued: t,
        expires: t + 86400,
        action,
        extensions: Default::default(),
    };
    e.check(&me, &p, t)?;
    insert(db, name, true, &e, "queued")?;
    Ok(e.event)
}
#[derive(Serialize, Deserialize)]
struct Receipt {
    received: String,
    digest: String,
    at: i64,
}
pub(crate) fn receive(db: &Connection, name: &str, s: &str) -> Result<String> {
    let me = device(db)?;
    let p = peer(db, name)?;
    let e: Event = verify(&p, s)?;
    e.check(&p, &me.card, now())?;
    let old:Option<(String,String)>=db.query_row("select body,receipt from events where peer=? and outbound=0 and (event=? or request=? or seq=?)",params![name,e.event,e.request,e.seq],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((body, receipt)) = old {
        ensure!(body == encode(&e)?, "conflict");
        return Ok(receipt);
    }
    authorize(db, name, &e)?;
    // A new wire event must not reopen an already claimed side effect.
    use Action::*;
    if matches!(
        e.action,
        Reply { .. } | Ack { .. } | Close | Done { .. } | Ask { .. } | Fault { .. }
    ) {
        for prior in history(db, name, false, &e.binding)? {
            if e.job != prior.job {
                continue;
            }
            match (&e.action, &prior.action) {
                (Fault { message: a, .. }, Fault { message: b, .. })
                | (Reply { message: a, .. }, Reply { message: b, .. })
                | (Ack { message: a }, Ack { message: b })
                | (Ask { message: a, .. }, Ask { message: b, .. })
                    if a == b =>
                {
                    bail!("duplicate_action")
                }
                (Close, Close) | (Done { .. }, Done { .. }) => bail!("duplicate_action"),
                _ => (),
            }
        }
    }
    insert(
        db,
        name,
        false,
        &e,
        if matches!(e.action, Action::Probe) {
            "probe"
        } else {
            "ready"
        },
    )?;
    let receipt = sign(
        &me.signer()?,
        &Receipt {
            received: e.event.clone(),
            digest: hash(s),
            at: now(),
        },
    )?;
    db.execute(
        "update events set receipt=? where peer=? and outbound=0 and event=?",
        params![receipt, name, e.event],
    )?;
    Ok(receipt)
}
pub(crate) fn confirm(db: &Connection, name: &str, s: &str) -> Result<()> {
    let r: Receipt = verify(&peer(db, name)?, s)?;
    let e = lookup(db, name, true, &r.received)?;
    ensure!(
        hash(sign(&device(db)?.signer()?, &e)?) == r.digest,
        "receipt_mismatch"
    );
    if db.execute("update events set state='peerReceived',receipt=? where peer=? and outbound=1 and event=? and state='sent'",params![s,name,e.event])?==1{audit(db,name,&e.event,"peerReceived",&hash(s))?}
    Ok(())
}
pub(crate) fn pending(db: &Connection, name: &str) -> Result<Option<String>> {
    let s:Option<String>=db.query_row("select body from events where peer=? and outbound=1 and state in ('queued','sent') and expires>? and last_try<=? order by last_try,seq limit 1",params![name,now(),now()-3],|r|r.get(0)).optional()?;
    let Some(s) = s else { return Ok(None) };
    let e: Event = decode(s.as_bytes())?;
    let me = device(db)?;
    e.check(&me.card, &peer(db, name)?, now())?;
    db.execute(
        "update events set state='sent',last_try=? where peer=? and outbound=1 and event=?",
        params![now(), name, e.event],
    )?;
    Ok(Some(sign(&me.signer()?, &e)?))
}
