//! A Windows OpenCode worker runs one CLI turn at a time inside the same Job.
//! The question and its durable reply claim are the mailbox between turns.
use super::*;
use crate::workflow::messages::{generations::Generations, CodexController, Identity, PublishLock};
use serde::Deserialize;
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
            (row["opencodeRequest"]["questionProtocol"] != 1
                && row["codexTask"]["questions"] != true)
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

    pub(in crate::workflow) fn withdraw_question(&mut self, row: &Value) -> Result<()> {
        let worker: Identity = serde_json::from_value(row.clone())?;
        if self.stage_withdrawal(&worker, "closed before starting the answer")? {
            self.save()?;
        }
        Ok(())
    }
}

pub(in crate::workflow) fn withdraw_question(
    state: &Path,
    row: &Value,
    lock: PublishLock,
) -> Result<()> {
    Inbox::read_locked(state, lock)?.withdraw_question(row)
}

fn binding(state: &Path, worker: &Identity, row: &Value) -> Result<Value> {
    let owner = controller::Owners::read(state)?
        .public(worker.scope())?
        .unwrap_or(Value::Null);
    ensure!(
        owner.is_null() || owner["active"] == true,
        "controller lease expired"
    );
    if let Some(task) = row.get("codexTask") {
        ensure!(
            CodexController::from_row(row).is_some_and(|controller| controller.is_current()),
            "reply from the original controller only"
        );
        ensure!(
            task["questions"] == true
                && task["threadId"].is_string()
                && task["turnId"].is_string()
                && task["cancelRequested"] != true
                && task["settling"] != true
                && row["worker"]["state"] == "running"
                && crate::workflow::managed_codex::stop(row).is_none(),
            "Codex is no longer waiting for this answer"
        );
        return Ok(json!({"session":task["threadId"],"turn":task["turnId"],
            "worker":task["process"],"owner":owner["generation"]}));
    }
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

fn current_park(row: &Value, question: &Message) -> bool {
    let task = &row["codexTask"];
    task["parkQuestions"] == true
        && row["worker"]["state"] == "waiting"
        && task["parked"]["messageId"] == question.message_id
        && task["parked"]["id"] == question.id
        && task["process"].is_null()
        && task["stop"].is_null()
        && task["cancelRequested"] != true
        && task["settling"] != true
        && question.additional_fields.get("withdrawn") != Some(&Value::Bool(true))
}

// One snapshot, no claim. An interrupted delivery stays visible for inspection.
pub(in crate::workflow) fn parked_questions(state: &Path) -> Result<Vec<Value>> {
    let (origin, home) = CodexController::current(true)?;
    let dir = state.join("dispatches");
    let owners = controller::Owners::read(state)?;
    let mut seen = std::collections::HashSet::new();
    let mut questions = Vec::new();
    for message in Inbox::snapshot(state)?.into_iter().rev() {
        let id = &message.worker.dispatch;
        if !seen.insert(id.clone()) || !valid_id(id) {
            continue;
        }
        let Some(question) = &message.question_payload else {
            continue;
        };
        // Unverifiable assignments hide only their own question. The inbox
        // and controller registry must still be readable for the whole query.
        let records = Generations::read(&dir, id);
        let Some(row) = records.assigned() else {
            continue;
        };
        let meta = &row["codexTask"];
        if !current_park(row, &message)
            || !CodexController::from_row(row).is_some_and(|c| c.matches(&origin, home.as_deref()))
            || !Identity::deserialize(row).is_ok_and(|worker| worker == message.worker)
            || message
                .worker
                .refusal(&records.message_boundary())
                .is_some()
            || !row["controllerOwner"].is_null()
            || owners.public(message.worker.scope())?.is_some()
        {
            continue;
        }
        questions.push(json!({
            "dispatch":id, "scope":message.worker.scope(), "title":meta["title"],
            "threadId":meta["threadId"], "cwd":row["cwd"], "questionId":message.id,
            "messageId":message.message_id, "state":message.delivery.state,
            "delivered":message.delivery.delivered(), "question":question.text,
            "requestedSandbox":meta["requestedSandbox"]
        }));
    }
    questions.reverse();
    Ok(questions)
}

pub(super) fn parked_task(state: &Path, question: &Message) -> Result<Option<Value>> {
    let worker = &question.worker;
    ensure!(valid_id(&worker.dispatch), "invalid question dispatch");
    let (_, row) = Assignment::read(state, &worker.dispatch)?;
    let task = &row["codexTask"];
    if task["parkQuestions"] != true {
        return Ok(None);
    }
    ensure!(
        CodexController::from_row(&row).is_some_and(|controller| controller.is_current()),
        "reply from the original controller and Codex home only"
    );
    ensure!(
        current_park(&row, question),
        "not the current parked Codex question"
    );
    let cwd = Path::new(row["cwd"].as_str().context("missing Codex directory")?);
    ensure!(
        cwd.is_absolute() && env::current_dir()?.canonicalize()? == cwd.canonicalize()?,
        "reply in the original Codex working directory"
    );
    Ok(Some(row))
}

pub(super) fn bind(
    state: &Path,
    mut row: Value,
    question: &Message,
    claim: &mut Message,
    parked: Option<&Value>,
) -> Result<Value> {
    ensure!(
        question.additional_fields.get("withdrawn") != Some(&Value::Bool(true)),
        "question withdrawn"
    );
    if let Some(saved) = parked {
        ensure!(saved == &row, "parked Codex task changed before reply");
        ensure!(
            question.delivery.delivered(),
            "verify question delivery before replying"
        );
        row["codexTask"]["process"] = crate::windows_process::current_identity()?;
        row["codexTask"]["parked"] = Value::Null;
        row["worker"]["state"] = json!("running");
    } else {
        ensure!(
            row["codexTask"]["parkQuestions"] != true,
            "Codex task changed before reply"
        );
    }
    let target = binding(state, &question.worker, &row)?;
    if !row["codexTask"].is_object() {
        let (worker, _) = backend::observe(state, &mut row.clone())?;
        ensure!(
            worker["state"] == "running",
            "OpenCode is no longer waiting for this answer"
        );
    }
    claim.additional_fields.insert("replyTarget".into(), target);
    if parked.is_some() {
        // The inbox lock serializes cancellation and concurrent answers. A
        // crash from this point is an interrupted run, never a second launch.
        let path = state
            .join("dispatches")
            .join(format!("{}.json", question.worker.dispatch));
        crate::workflow::write_json(&path, &row, None)?;
    }
    Ok(row)
}

// No model runs while the original controller decides. A reply is reserved
// once. Never send it again after an unconfirmed turn/start.
pub(in crate::workflow) fn codex_answer(row: &Value) -> Result<(String, String)> {
    let state = writable_state_dir()?;
    let worker: Identity = serde_json::from_value(row.clone())?;
    let started = Instant::now();
    loop {
        ensure!(
            started.elapsed() < Duration::from_secs(1800),
            "Codex answer timed out"
        );
        let inbox = Inbox::open(&state)?;
        let (assignment, current) = Assignment::read(&state, &worker.dispatch)?;
        ensure!(
            assignment.worker == worker && current["codexTask"] == row["codexTask"],
            "Codex task changed while waiting for an answer"
        );
        let index = inbox
            .open_question(&worker)
            .context("Codex question withdrawn")?;
        let question = &inbox.messages[index];
        let Some(claim) = pending_for(&inbox, question) else {
            drop(inbox);
            sleep(Duration::from_millis(250));
            continue;
        };
        let target = binding(&state, &worker, &current)?;
        ensure!(
            claim.additional_fields.get("replyTarget") == Some(&target)
                && target["worker"] == crate::windows_process::current_identity()?,
            "Codex reply target changed"
        );
        let uid = claim.message_id.clone();
        let text = claim
            .reply_payload
            .as_ref()
            .context("missing Codex reply")?
            .answer
            .clone();
        return Ok((uid, text));
    }
}

pub(in crate::workflow) fn begin_codex_answer(row: &Value, uid: &str) -> Result<()> {
    let state = writable_state_dir()?;
    let mut inbox = Inbox::open(&state)?;
    let worker: Identity = serde_json::from_value(row.clone())?;
    let (assignment, current) = Assignment::read(&state, &worker.dispatch)?;
    ensure!(
        assignment.worker == worker && current["codexTask"] == row["codexTask"],
        "Codex task changed before answer submission"
    );
    let question = inbox
        .open_question(&worker)
        .context("missing Codex question")?;
    let claim = pending_for(&inbox, &inbox.messages[question]).context("missing pending reply")?;
    let target = binding(&state, &worker, &current)?;
    ensure!(
        claim.message_id == uid && claim.additional_fields.get("replyTarget") == Some(&target),
        "Codex reply target changed before submission"
    );
    update(
        &mut inbox,
        uid,
        InputResult::Uncertain,
        Some("Codex turn start unconfirmed".into()),
        None,
        None,
    )
}

pub(in crate::workflow) fn accept_codex_answer(row: &Value, uid: &str) -> Result<()> {
    let state = writable_state_dir()?;
    let mut inbox = Inbox::open(&state)?;
    let worker: Identity = serde_json::from_value(row.clone())?;
    let (assignment, current) = Assignment::read(&state, &worker.dispatch)?;
    ensure!(
        assignment.worker == worker && current["codexTask"] == row["codexTask"],
        "Codex task changed before reply confirmation"
    );
    let index = inbox
        .open_question(&worker)
        .context("missing Codex question")?;
    let claim = reply_record(&inbox, uid)?;
    ensure!(
        claim.question_message_id == inbox.messages[index].message_id
            && claim.input_result == InputResult::Uncertain,
        "Codex reply claim changed"
    );
    if inbox.messages[index].delivery.state != State::Processed {
        inbox.messages[index].advance_delivery(State::Processed)?;
    }
    update(&mut inbox, uid, InputResult::Accepted, None, None, None)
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
