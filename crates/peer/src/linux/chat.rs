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
                matches!(
                    e.action,
                    Action::Done { .. } | Action::Fault { .. } | Action::Ask { .. }
                ),
                "notification_required"
            );
        }
        let msg = match &e.action {
            Action::Done { message, .. }
            | Action::Fault { message, .. }
            | Action::Ask { message, .. } => Some(message),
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
pub fn watch(name: &str) -> Result<()> {
    let db = open()?;
    loop {
        peer(&db, name)?;
        let next:Option<String>=db.query_row("select e.event from events e join chats c on c.peer=e.peer and c.binding=e.binding left join deliveries d on d.event=e.event and d.peer=e.peer where e.peer=? and e.outbound=0 and e.expires>? and e.state!='retired' and json_extract(e.body,'$.action.type') in ('done','ask','fault') and d.stage is null order by e.seq limit 1",params![name,now()],|r|r.get(0)).optional()?;
        if let Some(event) = next {
            let e = lookup(&db, name, false, &event)?;
            if matches!(e.action, Action::Done { .. })
                && db.query_row(
                    "select state from events where peer=? and outbound=0 and event=?",
                    params![name, event],
                    |r| r.get::<_, String>(0),
                )? == "ready"
            {
                host::process(&mut open()?, name, &event)?;
            }
            let status = std::process::Command::new(env::current_exe()?)
                .args(["peer", "wake", name, &event])
                .status()?;
            ensure!(status.success(), "chat_pending");
        }
        thread::sleep(Duration::from_secs(1))
    }
}

pub fn bound_controller(name: &str, event: &str) -> Result<Option<(String, Value)>> {
    let db = open()?;
    let e = lookup(&db, name, false, event)?;
    let target: Option<String> = db
        .query_row(
            "select local from chats where peer=? and binding=?",
            params![name, e.binding],
            |r| r.get(0),
        )
        .optional()?;
    target
        .map(|s| Ok((e.scope.scope, serde_json::from_str(&s)?)))
        .transpose()
}
