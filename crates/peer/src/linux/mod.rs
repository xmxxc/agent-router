pub mod chat;
use super::*;
use serde_json::json;
use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
mod host;
mod link;
fn root() -> Result<PathBuf> {
    let dir = PathBuf::from(env::var_os("WFC_PEER_HOME").context("WFC_PEER_HOME required")?);
    ensure!(dir.is_absolute(), "absolute_home");
    if !dir.exists() {
        fs::DirBuilder::new().mode(0o700).create(&dir)?
    }
    let m = fs::symlink_metadata(&dir)?;
    ensure!(
        m.is_dir()
            && dir.canonicalize()? == dir
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0,
        "private_home"
    );
    Ok(dir)
}
fn open() -> Result<Connection> {
    let path = root()?.join("peer.sqlite3");
    let f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0,
        "private_database"
    );
    let db = Connection::open(path)?;
    schema(&db)?;
    Ok(db)
}
fn file(path: impl AsRef<Path>) -> Result<String> {
    let mut s = String::new();
    fs::File::open(path)?
        .take(MAX as u64 + 1)
        .read_to_string(&mut s)?;
    ensure!(s.len() <= MAX, "oversize");
    Ok(s)
}
#[derive(Serialize, Deserialize)]
struct Offer {
    card: Card,
    nonce: String,
    expires: i64,
}
fn invalidate(db: &Connection, name: &str) -> Result<()> {
    db.execute(
        "update peers set lease=null,grant_json=null where alias=?",
        [name],
    )?;
    db.execute(
        "update events set state='retired' where peer=? and state in ('ready','queued','sent')",
        [name],
    )?;
    Ok(())
}
fn control(db: &Connection, a: &[&str]) -> Result<serde_json::Value> {
    match a {
        ["init"] => {
            ensure!(
                !db.query_row("select exists(select 1 from hub)", [], |r| r
                    .get::<_, bool>(0))?,
                "dedicated_hub"
            );
            let d = Device::new(id(), 1);
            db.execute("insert into device values(1,?)", [encode(&d)?])?;
            Ok(json!(d.card))
        }
        ["offer"] => {
            let d = device(db)?;
            let o = Offer {
                card: d.card.clone(),
                nonce: id(),
                expires: now() + 600,
            };
            Ok(json!({"offer":sign(&d.signer()?,&o)?,"fingerprint":hash(encode(&d.card)?)}))
        }
        ["add", name, path, fp] => {
            ensure!(label(name), "alias");
            let s = file(path)?;
            let s = s.trim();
            let payload = B64.decode(s.split('.').nth(1).context("offer")?)?;
            let o: Offer = decode(&payload)?;
            let p = &o.card;
            ensure!(
                label(&p.node) && p.node != device(db)?.card.node && hash(encode(p)?) == **fp,
                "fingerprint"
            );
            verify::<Offer>(p, s)?;
            ensure!(o.expires > now() && o.expires <= now() + 660, "expired");
            db.execute(
                "insert into peers(alias,node,card) values(?,?,?)",
                params![name, p.node, encode(p)?],
            )?;
            audit(db, name, &o.nonce, "paired", fp)?;
            Ok(json!(p))
        }
        ["rotate"] => {
            let old = device(db)?;
            let new = Device::new(
                old.card.node.clone(),
                old.card.epoch.checked_add(1).context("epoch")?,
            );
            let proof = sign(&old.signer()?, &new.card)?;
            db.execute("update device set data=?", [encode(&new)?])?;
            db.execute("update peers set lease=null,grant_json=null", [])?;
            db.execute(
                "update events set state='retired' where state in ('ready','queued','sent')",
                [],
            )?;
            audit(db, "local", "", "rotate", &hash(&proof))?;
            Ok(json!({"rotation":proof,"fingerprint":hash(encode(&new.card)?)}))
        }
        ["update", name, path, fp] => {
            let old = peer(db, name)?;
            let p: Card = verify(&old, file(path)?.trim())?;
            ensure!(
                p.node == old.node
                    && Some(p.epoch) == old.epoch.checked_add(1)
                    && hash(encode(&p)?) == **fp,
                "rotation"
            );
            invalidate(db, name)?;
            db.execute(
                "update peers set card=? where alias=?",
                params![encode(&p)?, name],
            )?;
            audit(db, name, "", "rotate", fp)?;
            Ok(json!(p))
        }
        ["grant", name, path] => {
            peer(db, name)?;
            let g: Grant = serde_json::from_str(&file(path)?)?;
            ensure!(g.expires > now() && g.expires <= now() + 86400, "expiry");
            let last:i64=db.query_row("select coalesce(max(cast(evidence as integer)),0) from audit where peer=? and stage='grant'",[name],|r|r.get(0))?;
            ensure!(i64::from(g.scope.generation) > last, "generation");
            db.execute(
                "update peers set grant_json=? where alias=?",
                params![encode(&g)?, name],
            )?;
            audit(db, name, "", "grant", &g.scope.generation.to_string())?;
            Ok(json!("granted"))
        }
        ["disconnect", name] | ["revoke", name] => {
            peer(db, name)?;
            if a[0] == "revoke" {
                invalidate(db, name)?;
                db.execute("update peers set revoked=1 where alias=?", [name])?;
            }
            db.execute("update peers set lease=null where alias=?", [name])?;
            audit(db, name, "", a[0], "")?;
            Ok(json!(a[0]))
        }
        ["list"] => {
            let mut q = db.prepare(
                "select alias,node,revoked,lease is not null,last_seen,error,route_index,(select count(*) from events where peer=alias and state in ('sent','queued')) from peers",
            )?;
            let rows=q.query_map([],|r|Ok(json!({"routeIndex":r.get::<_,Option<i64>>(6)?,"pending":r.get::<_,i64>(7)?,"alias":r.get::<_,String>(0)?,"node":r.get::<_,String>(1)?,"revoked":r.get::<_,bool>(2)?,"leased":r.get::<_,bool>(3)?,"lastSeen":r.get::<_,Option<i64>>(4)?,"error":r.get::<_,Option<String>>(5)?})))?;
            Ok(json!(rows.collect::<rusqlite::Result<Vec<_>>>()?))
        }
        ["probe", name] => {
            let x = "probe".to_string();
            Ok(json!(queue(
                db,
                name,
                id(),
                id(),
                Scope {
                    project: x.clone(),
                    scope: x.clone(),
                    role: x.clone(),
                    seat: x,
                    generation: 1
                },
                None,
                Action::Probe
            )?))
        }
        ["status", name] | ["wait", name] => {
            let mut q=db.prepare("select outbound,event,request,binding,state,seq,body,expires from events where peer=? order by rowid")?;
            let mut rows = q.query([name])?;
            let mut values = vec![];
            while let Some(r) = rows.next()? {
                let e: Event = decode(r.get::<_, String>(6)?.as_bytes())?;
                let mut v = json!({"out":r.get::<_,bool>(0)?,"event":e.event,"request":e.request,"binding":e.binding,"job":e.job,"state":r.get::<_,String>(4)?,"seq":e.seq,"type":json!(e.action)["type"],"expired":e.expires<=now()});
                if a[0] == "wait"
                    && !r.get::<_, bool>(0)?
                    && !matches!(e.action, Action::Dispatch { .. })
                {
                    v["action"] = json!(e.action)
                }
                values.push(v)
            }
            Ok(json!(values))
        }
        ["cancel", name, event] => {
            ensure!(db.execute("update events set state='cancelled' where peer=? and outbound=1 and event=? and state='queued'",params![name,event])?==1,"already_sent");
            audit(db, name, event, "cancelled", "")?;
            Ok(json!("cancelled"))
        }
        _ => host::control(db, a),
    }
}
pub fn run(a: Vec<String>) -> Result<()> {
    let args = a.iter().map(String::as_str).collect::<Vec<_>>();
    if args == ["--help"] {
        println!("wfc peer init | offer | add NAME FILE FINGERPRINT | rotate | update NAME FILE FINGERPRINT | grant NAME FILE | revoke NAME | list | doctor NAME | connect NAME [--detach] | serve --stdio | listen NAME | disconnect NAME | probe NAME | status NAME | wait NAME | cancel NAME EVENT | dispatch NAME REQUEST SCOPE_JSON_FILE TASK | process NAME EVENT | relay NAME | worker NAME | collect NAME ACCEPTED_EVENT | bind NAME DISPATCH_EVENT THREAD [SOCKET] | wake NAME EVENT | watch NAME | ack NAME EVENT | query NAME ACCEPTED_EVENT | reply NAME EVENT ANSWER_FILE | close NAME ACCEPTED_EVENT | audit NAME | resolve NAME EVENT not-sent DIGEST EVIDENCE_FILE");
        return Ok(());
    }
    let mut db = open()?;
    match args.as_slice() {
        ["connect", ..] | ["serve", ..] | ["listen", ..] | ["doctor", ..] | ["relay", ..] => {
            link::run(&mut db, &args)
        }
        ["worker", name] => host::worker(&mut db, name),
        ["process", name, event] => host::process(&mut db, name, event),
        _ => {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let v = control(&tx, &args)?;
            tx.commit()?;
            println!("{v}");
            Ok(())
        }
    }
}
