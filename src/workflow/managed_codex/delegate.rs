//! Foreground one-shot supervision for Desktop shells that cannot detach.
//! The worker owns the native thread and issues done only after clean shutdown.
use super::{emit, executable, session, valid_title, writable_state_dir, USAGE};
use crate::workflow::{
    messages::{
        self,
        relay::{CodexTask, Relay},
        Done,
    },
    Dispatch,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::Write,
    path::Path,
};
use uuid::Uuid;

pub(super) fn run(args: &[&str]) -> Result<()> {
    let mut values = std::collections::BTreeMap::new();
    let mut questions = false;
    let mut workspace_write = false;
    let mut args = args.iter().copied();
    while let Some(flag) = args.next() {
        if flag == "--questions" {
            ensure!(!questions, "duplicate {flag}");
            questions = true;
            continue;
        }
        if flag == "--workspace-write" {
            ensure!(!workspace_write, "duplicate {flag}");
            workspace_write = true;
            continue;
        }
        ensure!(
            matches!(
                flag,
                "--title" | "--task" | "--model" | "--effort" | "--max-questions"
            ),
            "{USAGE}"
        );
        let value = args
            .next()
            .filter(|v| !v.trim().is_empty() && !v.starts_with("--"))
            .with_context(|| format!("missing value for {flag}"))?;
        if matches!(flag, "--model" | "--effort") {
            ensure!(
                !value.starts_with('-')
                    && !value.contains(char::is_whitespace)
                    && !value.contains(char::is_control),
                "invalid {flag}"
            );
        }
        ensure!(values.insert(flag, value).is_none(), "duplicate {flag}");
    }
    let title = valid_title(values.get("--title").context(USAGE)?)?;
    let task = Path::new(values.get("--task").context(USAGE)?);
    let limit = match values.get("--max-questions") {
        Some(value) => {
            ensure!(!questions, "choose --questions or --max-questions");
            value
                .parse::<u8>()
                .ok()
                .filter(|n| (1..=8).contains(n))
                .context("--max-questions requires 1 to 8")?
        }
        None => u8::from(questions),
    };
    let options = json!({
        "title": title, "questions": limit > 0, "maxQuestions": limit, "questionCount": 0,
        "requestedSandbox": if workspace_write { "workspaceWrite" } else { "readOnly" },
        "requestedModel": values.get("--model"), "requestedEffort": values.get("--effort"),
    });
    let exe = executable()?;
    let state = writable_state_dir()?;
    let scope = format!("codex-{}", Uuid::new_v4().simple());
    let report = state.join("codex-reports").join(format!("{scope}.json"));
    let mut task_text = fs::read_to_string(task).context("read Codex task")?;
    ensure!(!task_text.trim().is_empty(), "empty Codex task");
    if limit > 0 {
        task_text.push_str(&format!(
            "\n\nWFC: You may ask at most {limit} questions in this task, one per turn. "
        ));
        task_text.push_str(r#"If a decision is needed, use your entire final answer to send exactly one JSON object {"wfcQuestion":"your question"}. No code fence. End the turn and wait. The next message is the controller's answer. When finished reply normally. Do not ask for or grant permissions via this channel."#);
    }
    let mut previous: Option<Task> = None;
    let (row, run) = loop {
        let mut result = None;
        let launch = || {
            let mut task = if let Some(task) = previous.take() {
                task
            } else {
                Task::create(task, &scope, &report, options.clone())?
            };
            let id = task.row["dispatch"]
                .as_str()
                .context("missing dispatch")?
                .to_owned();
            let run = task.turn(&task_text, title);
            if run.is_ok() && task.question.is_some() {
                result = Some((task, run));
                return Ok(id);
            }
            // Resolve cancel vs. completion once, under the ledger lock. The
            // server is now closed. No further turns may be started by this task.
            task.row["codexTask"]["settling"] = json!(true);
            if task.cancel_or_save()? {
                bail!("Codex task cancelled: {id}");
            }
            let run = run.and_then(|()| {
                let report = report.to_str().context("invalid report path")?;
                let attempt = task.row["attempt"].as_str().context("missing attempt")?;
                let args = ["--report", report, "--attempt", attempt].map(OsString::from);
                Done::parse(&args)?.run_for(false, id.clone())?;
                Ok(())
            });
            if let Err(error) = &run {
                let reason = error
                    .downcast_ref::<Stop>()
                    .copied()
                    .unwrap_or(Stop::Unknown);
                task.row["codexTask"]["stop"] = json!(reason);
                task.row["worker"]["state"] = json!(reason.detail().0);
                task.save()?;
                messages::publish_windows_stop(&state, &id)?;
            } else {
                task.row["worker"] = json!({"state":"exited","exit_code":0});
                task.save()?;
            }
            result = Some((task, run));
            Ok(id)
        };
        Relay::run_task(
            &scope,
            CodexTask {
                executable: &exe,
                launch: Box::new(launch),
            },
        )?;
        let (task, run) = result.context("missing Codex dispatch")?;
        if run.is_ok() && task.question.is_some() {
            previous = Some(task);
            continue;
        }
        break (task.row, run);
    };
    let id = row["dispatch"].as_str().context("missing dispatch")?;
    let receipt = messages::history(&state, id)?
        .into_iter()
        .rev()
        .find(|m| {
            m["to"] == "controller" && m["attempt"] == row["attempt"] && m["delivered"] == true
        })
        .context("no matching delivered receipt")?;
    emit(
        &json!({"title":title, "threadId":row["codexTask"]["threadId"],"turnId":row["codexTask"]["turnId"],
        "dispatch":id,"scope":scope,"report":receipt["report"],"messageId":receipt["messageId"],
        "state":receipt["state"],"type":receipt["type"],"kind":receipt["kind"]}),
    )?;
    run
}

pub(super) struct Task {
    pub(super) path: std::path::PathBuf,
    row: Value,
    question: Option<String>,
    reply: Option<String>,
}

impl Task {
    fn create(task: &Path, scope: &str, report: &Path, mut metadata: Value) -> Result<Self> {
        let state = writable_state_dir()?;
        let controller = Uuid::parse_str(&env::var("CODEX_THREAD_ID")?)?;
        metadata["controller"] = json!(controller.to_string());
        metadata["process"] = crate::windows_process::current_identity()?;
        let row = Dispatch {
            role: Some("codex"),
            host: None,
            task,
            cwd: &env::current_dir()?,
            report: Some(report),
            scope: Some(scope),
            owner_token: None,
            worker: &[],
            codex_task: Some(metadata),
        }
        .run()?;
        let id = row["dispatch"].as_str().context("missing dispatch")?;
        eprintln!("wfc codex relay ready, scope {scope}, dispatch {id}");
        Ok(Self {
            path: state.join("dispatches").join(format!("{id}.json")),
            row,
            question: None,
            reply: None,
        })
    }

    pub(super) fn requested_model(&self) -> Option<&str> {
        self.row["codexTask"]["requestedModel"].as_str()
    }

    pub(super) fn workspace_write(&self) -> bool {
        self.row["codexTask"]["requestedSandbox"] == "workspaceWrite"
    }

    pub(super) fn requested_effort(&self) -> Option<&str> {
        self.row["codexTask"]["requestedEffort"].as_str()
    }

    fn turn(&mut self, prompt: &str, title: &str) -> Result<()> {
        if self.question.take().is_some() {
            let (uid, answer) = messages::codex_answer(&self.row)?;
            self.reply = Some(uid);
            let id = Uuid::parse_str(
                self.row["codexTask"]["threadId"]
                    .as_str()
                    .context("missing child")?,
            )?;
            session(Some(id), Some(&answer), None, 0, Some(self))?;
        } else {
            session(None, Some(prompt), Some(title), 0, Some(self))?;
        }
        if let Some(question) = &self.question {
            let dispatch = self.row["dispatch"].as_str().context("missing dispatch")?;
            let attempt = self.row["attempt"].as_str().context("missing attempt")?;
            let turn = self.row["codexTask"]["turnId"]
                .as_str()
                .context("missing question turn")?;
            messages::Ask::codex_question(dispatch, attempt, turn, question)?;
        }
        Ok(())
    }

    pub(super) fn verify_previous(&self, thread: &Value) -> Result<()> {
        let turn = thread["turns"]
            .as_array()
            .and_then(|ts| ts.last())
            .context("missing last Codex turn")?;
        if turn["id"] != self.row["codexTask"]["turnId"] || turn["status"] != "completed" {
            return Err(Stop::Changed.into());
        }
        Ok(())
    }

    pub(super) fn begin_answer(&self) -> Result<()> {
        if let Some(uid) = &self.reply {
            messages::begin_codex_answer(&self.row, uid)?;
        }
        Ok(())
    }

    fn save(&mut self) -> Result<()> {
        ensure!(!self.cancel_or_save()?, "Codex task cancelled");
        Ok(())
    }

    fn cancel_or_save(&mut self) -> Result<bool> {
        let state = writable_state_dir()?;
        let _lock = messages::lock_for_publish(&state)?;
        let current = crate::workflow::read_record(&self.path)?;
        ensure!(
            crate::workflow::assignment::same_publication_identity(&current, &self.row)
                && current["codexTask"]["process"] == self.row["codexTask"]["process"]
                && current["worker"]["state"] == "running",
            "Codex task changed while running"
        );
        let cancelled = current["codexTask"]["cancelRequested"] == true;
        if cancelled {
            if self.row["codexTask"]["settling"] != true {
                return Ok(true);
            }
            self.row["codexTask"]["cancelRequested"] = json!(true);
            self.row["worker"]["state"] = json!("cancelled");
        }
        crate::workflow::write_json(&self.path, &self.row, None)?;
        if cancelled {
            messages::withdraw_question(&state, &self.row, _lock)?;
        }
        Ok(cancelled)
    }

    pub(super) fn record_thread(&mut self, thread: Uuid, response: &Value) -> Result<()> {
        let reported_model = response["model"].as_str();
        let model_changed = self.reply.is_some()
            && (reported_model.is_none()
                || self.row["codexTask"]["model"].as_str() != reported_model);
        let policy = &response["sandbox"];
        self.row["codexTask"]["threadId"] = json!(thread.to_string());
        self.row["codexTask"]["model"] = json!(reported_model);
        self.row["codexTask"]["sandbox"] = policy["type"].clone();
        self.save()?;
        let confirmed = if self.workspace_write() {
            let cwd = env::current_dir()?.canonicalize()?;
            policy["type"] == "workspaceWrite"
                && response["approvalPolicy"] == "on-request"
                && response["cwd"]
                    .as_str()
                    .filter(|p| Path::new(p).is_absolute())
                    .and_then(|p| Path::new(p).canonicalize().ok())
                    .is_some_and(|p| p == cwd)
                && policy["networkAccess"] == false
                && policy["excludeTmpdirEnvVar"] == true
                && policy["excludeSlashTmp"] == true
                && policy["writableRoots"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
        } else {
            policy["type"] == "readOnly"
        };
        if !confirmed {
            return Err(Stop::SandboxMismatch.into());
        }
        if model_changed
            || (self.requested_model().is_some() && self.requested_model() != reported_model)
        {
            return Err(Stop::ModelMismatch.into());
        }
        Ok(())
    }

    pub(super) fn record_turn(&mut self, turn: &str) -> Result<()> {
        if let Some(uid) = &self.reply {
            let first = self.row["codexTask"]["turnId"].clone();
            ensure!(first != turn, "Codex did not start a new turn");
            messages::accept_codex_answer(&self.row, uid)?;
            self.row["codexTask"]["questionTurnId"] = first;
        }
        self.row["codexTask"]["turnId"] = json!(turn);
        self.save()
    }

    pub(super) fn report(&self) -> &Path {
        Path::new(
            self.row["report"]
                .as_str()
                .expect("checked dispatch report"),
        )
    }
}

pub(super) fn cancel(id: &str) -> Result<()> {
    use crate::workflow::{controller, read_record, valid_id, write_json};
    ensure!(valid_id(id), "invalid dispatch ID");
    let state = writable_state_dir()?;
    let path = state.join("dispatches").join(format!("{id}.json"));
    let _lock = messages::lock_for_publish(&state)?;
    let mut row = read_record(&path)?;
    ensure!(
        row["dispatch"] == id && row["codexTask"].is_object(),
        "not a Codex task"
    );
    let origin = Uuid::parse_str(&env::var("CODEX_THREAD_ID")?)?;
    ensure!(
        row["codexTask"]["controller"] == origin.to_string(),
        "cancel from the original controller only"
    );
    let scope = row["scope"].as_str().context("missing scope")?;
    controller::Owners::read(&state)?.require(
        scope,
        controller::token(None).as_deref(),
        "cancel",
    )?;
    ensure!(
        row["worker"]["state"] == "running"
            && row["codexTask"]["settling"] != true
            && stop(&row).is_none(),
        "Codex task is no longer running"
    );
    row["codexTask"]["cancelRequested"] = json!(true);
    write_json(&path, &row, None)?;
    messages::withdraw_question(&state, &row, _lock)?;
    emit(&json!({"dispatch":id,"cancelRequested":true}))
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::workflow) enum Stop {
    Failed,
    MissingAnswer,
    Approval,
    Interaction,
    Changed,
    ModelMismatch,
    SandboxMismatch,
    TrustRequired,
    QuestionLimit,
    Unknown,
    SupervisorLost,
}

impl Stop {
    pub(in crate::workflow) fn detail(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Failed => (
                "exited",
                "turn_failed",
                "Codex reported a failed turn. Check the original thread.",
            ),
            Self::MissingAnswer => (
                "blocked",
                "missing_answer",
                "Codex completed without a final answer.",
            ),
            Self::Approval => (
                "blocked",
                "approval_required",
                "Codex requested approval. No approval was granted. Review the thread manually.",
            ),
            Self::Interaction => (
                "blocked",
                "interaction_required",
                "Codex requested interaction. Review the thread manually.",
            ),
            Self::Changed => (
                "blocked",
                "conversation_changed",
                "The original Codex conversation advanced. The old answer was not sent.",
            ),
            Self::ModelMismatch => (
                "blocked",
                "model_mismatch",
                "Codex did not confirm the expected model. No new turn was sent.",
            ),
            Self::SandboxMismatch => (
                "blocked",
                "sandbox_mismatch",
                "Codex did not confirm the requested sandbox. No new turn was sent.",
            ),
            Self::TrustRequired => (
                "blocked",
                "project_trust_required",
                "Open an already trusted Git worktree root. WFC will not add project trust.",
            ),
            Self::QuestionLimit => (
                "blocked",
                "question_limit",
                "Codex reached the question limit. Review the original thread.",
            ),
            Self::Unknown => (
                "unknown",
                "turn_unknown",
                "Codex task outcome is unconfirmed. Check the thread before retrying.",
            ),
            Self::SupervisorLost => (
                "unknown",
                "supervisor_lost",
                "WFC task process stopped. The Codex turn outcome is unknown.",
            ),
        }
    }
}
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail().2)
    }
}
impl std::error::Error for Stop {}

pub(in crate::workflow) fn stop(row: &Value) -> Option<Stop> {
    use crate::windows_process as process;
    use std::os::windows::io::AsRawHandle;
    let task = row.get("codexTask")?;
    if row["worker"]["state"] == "cancelled" {
        return None;
    }
    if !task["stop"].is_null() {
        return serde_json::from_value(task["stop"].clone()).ok();
    }
    if row["worker"]["state"] != "running" {
        return None;
    }
    match process::open(&task["process"]).ok()? {
        None => Some(Stop::SupervisorLost),
        Some(handle) => process::exit_code(handle.as_raw_handle())
            .ok()?
            .map(|_| Stop::SupervisorLost),
    }
}

pub(in crate::workflow) fn observe(row: &mut Value) {
    if let Some(stop) = stop(row) {
        row["worker"]["state"] = json!(stop.detail().0);
    }
}

pub(super) fn save_report(task: &mut Task, thread: &Value, turn: &str) -> Result<()> {
    let items = thread["turns"]
        .as_array()
        .context("missing Codex turns")?
        .iter()
        .find(|t| t["id"] == turn && t["status"] == "completed")
        .and_then(|t| t["items"].as_array())
        .context("no completed Codex turn")?;
    let answer = items
        .iter()
        .rev()
        .find(|item| {
            item["type"] == "agentMessage"
                && (item["phase"].is_null() || item["phase"] == "final_answer")
        })
        .and_then(|item| item["text"].as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or(Stop::MissingAnswer)?;
    if task.row["codexTask"]["questions"] == true {
        if let Ok(value) = serde_json::from_str::<Value>(answer) {
            if let Some(question) = value.get("wfcQuestion") {
                let question = question
                    .as_str()
                    .map(str::trim)
                    .filter(|q| !q.is_empty() && q.len() <= 2048 && !q.contains(char::is_control))
                    .ok_or(Stop::Interaction)?;
                if value.as_object().is_none_or(|v| v.len() != 1) {
                    return Err(Stop::Interaction.into());
                }
                let meta = &mut task.row["codexTask"];
                let count = meta["questionCount"]
                    .as_u64()
                    .context("missing question count")?;
                if count
                    >= meta["maxQuestions"]
                        .as_u64()
                        .context("missing question limit")?
                {
                    return Err(Stop::QuestionLimit.into());
                }
                meta["questionCount"] = json!(count + 1);
                task.save()?;
                task.question = Some(question.to_owned());
                return Ok(());
            }
        }
    }
    let title = &task.row["codexTask"]["title"];
    let mut out = File::create_new(task.report())?;
    writeln!(
        out,
        "{}",
        json!({"title": title, "threadId":thread["id"], "turnId":turn, "answer":answer})
    )?;
    Ok(out.sync_all()?)
}
