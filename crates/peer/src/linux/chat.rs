//! Only a local controller can bind a verified chat. No host locator is serialized on the wire.
use super::*;
use serde_json::Value;
pub struct Chat {
    db: Connection,
    name: String,
    event: String,
    binding: String,
    pub scope: String,
    pub notice: Value,
}
impl Chat {
    pub fn open(name: &str, event: &str, register: bool) -> Result<Self> {
        let db = open()?;
        db.execute_batch("create table if not exists chats(peer text,binding text,local text,primary key(peer,binding));
create table if not exists deliveries(peer text,event text,stage text,primary key(peer,event));")?;
        let e = lookup(&db, name, register, event)?;
        let me = device(&db)?.card;
        let p = peer(&db, name)?;
        if register {
            e.check(&me, &p, now())?;
            ensure!(
                matches!(e.action, Action::Dispatch { .. }),
                "dispatch_required"
            );
        } else {
            e.check(&p, &me, now())?;
            ensure!(
                matches!(e.action, Action::Done { .. } | Action::Ask { .. }),
                "notification_required"
            );
        }
        let msg = match &e.action {
            Action::Done { message, .. } | Action::Ask { message, .. } => Some(message),
            _ => None,
        };
        let notice = json!({"event":event,"peer":name,"binding":e.binding,"scope":e.scope.scope,"job":e.job,"messageId":msg,"type":json!(e.action)["type"]});
        Ok(Self {
            db,
            name: name.to_owned(),
            event: event.to_owned(),
            binding: e.binding,
            scope: e.scope.scope,
            notice,
        })
    }
    pub fn register(&self, target: &Value) -> Result<()> {
        self.db.execute(
            "insert into chats values(?,?,?)",
            params![self.name, self.binding, encode(target)?],
        )?;
        Ok(())
    }
    pub fn target(&self) -> Result<Value> {
        let s: String = self
            .db
            .query_row(
                "select local from chats where peer=? and binding=?",
                params![self.name, self.binding],
                |r| r.get(0),
            )
            .context("chat_not_bound")?;
        Ok(serde_json::from_str(&s)?)
    }
    pub fn check(&self) -> Result<()> {
        let e = lookup(&self.db, &self.name, false, &self.event)?;
        e.check(&peer(&self.db, &self.name)?, &device(&self.db)?.card, now())
    }
    pub fn stage(&self) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "select stage from deliveries where peer=? and event=?",
                params![self.name, self.event],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn record(&self, stage: &str) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        if stage == "intent" {
            tx.execute(
                "insert into deliveries values(?,?,'intent')",
                params![self.name, self.event],
            )?;
        } else {
            ensure!(
                tx.execute(
                    "update deliveries set stage=? where peer=? and event=? and stage!='observed'",
                    params![stage, self.name, self.event]
                )? == 1,
                "chat_conflict"
            );
        }
        audit(&tx, &self.name, &self.event, stage, "")?;
        tx.commit()?;
        Ok(())
    }
}
