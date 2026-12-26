//! A Windows OpenCode worker runs one CLI turn at a time inside the same Job.
//! The question and its durable reply claim are the mailbox between turns.
use super::*;
use crate::workflow::messages::{Identity, PublishLock};
use std::{env, io, process::Child};

fn pending_for<'a>(inbox: &'a Inbox, question: &Message) -> Option<&'a Message> {
    inbox.messages.iter().find(|m| {
        m.worker == question.worker
            && m.reply_payload.as_ref().is_some_and(|r| {
                r.question_message_id == question.message_id
                    && r.input_result == InputResult::Pending
            })
    })
}

impl Inbox {
    pub(in crate::workflow::messages) fn open_question(&self, worker: &Identity) -> Option<usize> {
        self.messages.iter().rposition(|question| {
            question.worker == *worker
                && question.question_payload.is_some()
                && question.additional_fields.get("withdrawn") != Some(&Value::Bool(true))
                && !self.messages.iter().any(|m| {
                    m.worker == *worker
                        && m.reply_payload.as_ref().is_some_and(|r| {
                            r.question_message_id == question.message_id
                                && r.input_result == InputResult::Accepted
                        })
                })
        })
    }

    pub(in crate::workflow::messages) fn require_no_open_question(
        &self,
        assignment: &Assignment,
        row: &Value,
    ) -> Result<()> {
        ensure!(
            row["opencodeRequest"]["questionProtocol"] != 1
                || self.open_question(&assignment.worker).is_none(),
            "a question is awaiting an answer; end this turn before continuing"
        );
        Ok(())
    }

    // Commit the withdrawal, any pending reply and the stop notice together.
    pub(in crate::workflow::messages) fn stage_withdrawal(
        &mut self,
        worker: &Identity,
        reason: &str,
    ) -> Result<bool> {
        let Some(index) = self.open_question(worker) else {
            return Ok(false);
        };
        let question = &mut self.messages[index];
        question
            .additional_fields
            .insert("withdrawn".into(), json!(true));
        question.original_row = None;
        if let Some(claim) = pending_for(self, &self.messages[index]) {
            let uid = claim.message_id.clone();
            stage_update(
                self,
                &uid,
                InputResult::NotSubmitted,
                Some(reason.into()),
                None,
                None,
            )?;
        }
        Ok(true)
    }
}

pub(in crate::workflow) fn withdraw_question(
    state: &Path,
    row: &Value,
    lock: PublishLock,
) -> Result<()> {
    let mut inbox = Inbox::read_locked(state, lock)?;
    let worker: Identity = serde_json::from_value(row.clone())?;
    if inbox.stage_withdrawal(&worker, "closed before starting the answer")? {
        inbox.save()?;
    }
    Ok(())
}

fn binding(state: &Path, worker: &Identity, row: &Value) -> Result<Value> {
    let owner = controller::Owners::read(state)?
        .public(worker.scope())?
        .unwrap_or(Value::Null);
    ensure!(
        owner.is_null() || owner["active"] == true,
        "controller lease expired"
    );
    ensure!(
        row["host"] == "opencode"
            && row["backend"] == "bundled"
            && row["opencodeRequest"]["questionProtocol"] == 1
            && row["create"]["opencodeSession"] == row["hostSession"]
            && row["hostSession"].is_string()
            && row["hostSession"] == row["opencodeRequest"]["id"]
            && !backend::close_blocks_callback(state, row)?,
        "reply requires a current Windows OpenCode question"
    );
    Ok(
        json!({"generation":row["windowsExecution"],"session":row["hostSession"],
        "worker":row["create"]["identity"]["worker"],"owner":owner["generation"]}),
    )
}

pub(super) fn bind(
    state: &Path,
    row: &Value,
    question: &Message,
    claim: &mut Message,
) -> Result<()> {
    ensure!(
        question.additional_fields.get("withdrawn") != Some(&Value::Bool(true)),
        "question withdrawn"
    );
    let target = binding(state, &question.worker, row)?;
    let (worker, _) = backend::observe(state, &mut row.clone())?;
    ensure!(
        worker["state"] == "running",
        "OpenCode is no longer waiting for this answer"
    );
    claim.additional_fields.insert("replyTarget".into(), target);
    Ok(())
}

pub(super) fn wait(
    state: &Path,
    row: &Value,
    uid: &str,
    question: u64,
    dispatch: &str,
) -> Result<Value> {
    let start = Instant::now();
    loop {
        let inbox = Inbox::open(state)?;
        let reply = reply_record(&inbox, uid)?;
        match reply.input_result {
            InputResult::Accepted => return Ok(json!({"replied":question, "dispatch":dispatch})),
            InputResult::Pending | InputResult::Uncertain => (),
            _ => bail!(
                "answer to question {question} failed: {}",
                reply.diagnostic.as_deref().unwrap_or("input refused")
            ),
        }
        drop(inbox);
        ensure!(start.elapsed() < Duration::from_secs(20) && !backend::close_blocks_callback(state, row)?,
            "answer to question {question} pending confirmation; inspect status before further input");
        sleep(Duration::from_millis(100));
    }
}

pub(in crate::workflow) fn next_turn(
    session: &str,
    exit_code: u32,
    mut spawn: impl FnMut(&str) -> io::Result<Child>,
) -> Result<Option<Child>> {
    let state = writable_state_dir()?;
    let dispatch = env::var("WFC_DISPATCH")?;
    let attempt = env::var("WFC_ATTEMPT")?;
    let identity = crate::windows_process::current_identity()?;
    loop {
        let mut inbox = Inbox::open(&state)?;
        let (assignment, row) = Assignment::current(&state, &dispatch, Some(&attempt), None)?;
        let worker = &assignment.worker;
        let Some(index) = inbox.open_question(worker) else {
            backend::windows::record_opencode_exit(&state, &row, session, &identity, exit_code)?;
            return Ok(None);
        };
        let question = &inbox.messages[index];
        let Some(claim) = pending_for(&inbox, question) else {
            drop(inbox);
            sleep(Duration::from_millis(250));
            continue;
        };
        ensure!(
            row["create"]["identity"]["worker"] == identity && row["hostSession"] == session,
            "OpenCode supervisor does not match the original execution"
        );
        let uid = claim.message_id.clone();
        let reply = claim.reply_payload.as_ref().context("missing reply")?;
        let text = format!(
            "[router] Answer to question {}: {}",
            question.id, reply.answer
        );
        let authorized = binding(&state, worker, &row)
            .is_ok_and(|target| claim.additional_fields.get("replyTarget") == Some(&target));
        if !authorized {
            update(
                &mut inbox,
                &uid,
                InputResult::NotSubmitted,
                Some("OpenCode execution or controller changed".into()),
                None,
                None,
            )?;
            continue;
        }
        inbox.require_question_round(&assignment, &row, Some(&attempt))?;
        // Close and takeover publish under this same lock. Persist uncertainty
        // before crossing the process boundary, so a crash cannot replay input.
        update(
            &mut inbox,
            &uid,
            InputResult::Uncertain,
            Some("OpenCode turn launch not confirmed".into()),
            None,
            None,
        )?;
        let child = match spawn(&text) {
            Ok(child) => child,
            Err(error) => {
                update(
                    &mut inbox,
                    &uid,
                    InputResult::DefinitelyNotSent,
                    Some(format!("start OpenCode turn: {error}")),
                    None,
                    None,
                )?;
                continue;
            }
        };
        if inbox.messages[index].delivery.state != State::Processed {
            inbox.messages[index].advance_delivery(State::Processed)?;
        }
        update(&mut inbox, &uid, InputResult::Accepted, None, None, None)?;
        return Ok(Some(child));
    }
}
