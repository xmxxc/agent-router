//! A dedicated pair of certificate-pinned mailboxes per hub database.
use super::*;
#[derive(Serialize, Deserialize)]
struct Poll {
    remove: Option<String>,
    put: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Letter {
    data: Option<String>,
    receipt: Option<String>,
}
pub(super) fn serve(db: &mut Connection, w: &mut dyn Wire, side: bool) -> Result<()> {
    db.execute_batch("create table if not exists mail(dest integer, key text primary key, cipher text, expiry integer)")?;
    loop {
        let poll: Poll = decode(&w.recv()?)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "delete from mail where expiry<=? or (dest=? and key=?)",
            params![now(), side, poll.remove],
        )?;
        if let Some(cipher) = poll.put {
            ensure!(
                (64..=230000).contains(&cipher.len()) && B64.decode(&cipher).is_ok(),
                "ciphertext"
            );
            ensure!(
                tx.query_row("select count(*) from mail where dest=?", [!side], |r| r
                    .get::<_, i64>(0))?
                    < 256
                    || tx.query_row(
                        "select exists(select 1 from mail where dest=? and key=?)",
                        params![!side, hash(&cipher)],
                        |r| r.get::<_, bool>(0)
                    )?,
                "quota"
            );
            tx.execute(
                "insert or ignore into mail values(?,?,?,?)",
                params![!side, hash(&cipher), cipher, now() + 86400],
            )?;
        }
        let get: Option<String> = tx
            .query_row(
                "select cipher from mail where dest=? order by rowid limit 1",
                [side],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        w.send(encode(&get)?.as_bytes())?;
        thread::sleep(Duration::from_millis(250))
    }
}
pub(super) fn client(db: &mut Connection, name: &str, lease: &str, w: &mut dyn Wire) -> Result<()> {
    let p = peer(db, name)?;
    let me = device(db)?;
    let pk = crypto_box::PublicKey::from(key(&p.seal)?);
    let sk = SecretKey::from(key(&me.private)?);
    let mut remove = None;
    let mut receipt = None;
    loop {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        leased(&tx, name, lease)?;
        ensure!(
            device(&tx)?.card == me.card && peer(&tx, name)? == p,
            "rotated"
        );
        // Keep each letter stable while the recipient is offline. Receipts
        // get their own letter so a different piggyback never fills the spool.
        let data = if receipt.is_none() {
            pending(&tx, name)?
        } else {
            None
        };
        let sent = data
            .as_ref()
            .map(|s| verify::<Event>(&me.card, s))
            .transpose()?;
        let put = if data.is_some() || receipt.is_some() {
            let body = encode(&Letter { data, receipt })?;
            let digest = hash(encode(&(&p, &me.card, &body))?);
            let prior: Option<String> = tx
                .query_row(
                    "select cipher from sealed where peer=? and digest=?",
                    params![name, digest],
                    |r| r.get(0),
                )
                .optional()?;
            Some(if let Some(prior) = prior {
                prior
            } else {
                let cipher = B64.encode(
                    pk.seal(&mut OsRng, body.as_bytes())
                        .map_err(|_| anyhow::anyhow!("seal"))?,
                );
                tx.execute(
                    "insert into sealed values(?,?,?)",
                    params![name, digest, cipher],
                )?;
                cipher
            })
        } else {
            None
        };
        tx.commit()?;
        w.send(encode(&Poll { put, remove })?.as_bytes())?;
        let incoming: Option<String> = decode(&w.recv()?)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        leased(&tx, name, lease)?;
        if let Some(e) = sent {
            tx.execute("insert into audit select ?,?,?,'relayStored','' where not exists(select 1 from audit where peer=? and event=? and stage='relayStored')",params![now(),name,e.event,name,e.event])?;
        }
        remove = incoming.as_ref().map(hash);
        receipt = None;
        if let Some(s) = incoming {
            let b = B64.decode(s)?;
            ensure!(b.len() >= 48, "ciphertext");
            let l: Letter = decode(&sk.unseal(&b).map_err(|_| anyhow::anyhow!("unseal"))?)?;
            if let Some(r) = l.receipt {
                confirm(&tx, name, &r)?
            }
            if let Some(d) = l.data {
                receipt = Some(receive(&tx, name, &d)?)
            }
        }
        tx.commit()?;
    }
}
