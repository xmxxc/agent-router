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
    let (title, task) = match args {
        ["--title", title, "--task", task] | ["--task", task, "--title", title] => {
            (valid_title(title)?, Path::new(task))
        }
        _ => bail!("{USAGE}"),
    };
    let exe = executable()?;
    let state = writable_state_dir()?;
    let scope = format!("codex-{}", Uuid::new_v4().simple());
    let report = state.join("codex-reports").join(format!("{scope}.json"));
    let cwd = env::current_dir()?;
    let task_text = fs::read_to_string(task).context("read Codex task")?;
    ensure!(!task_text.trim().is_empty(), "empty Codex task");
    let mut result = None;
    let launch = || {
        let controller = Uuid::parse_str(&env::var("CODEX_THREAD_ID")?)?;
        let row = Dispatch {
            role: Some("codex"),
            host: None,
            task,
            cwd: &cwd,
            report: Some(&report),
            scope: Some(&scope),
            owner_token: None,
            worker: &[],
            codex_task: Some(json!({"title":title,"controller":controller.to_string(),
                "process":crate::windows_process::current_identity()?})),
        }
        .run()?;
        let id = row["dispatch"]
            .as_str()
            .context("missing dispatch")?
            .to_owned();
        eprintln!("wfc codex relay ready, scope {scope}, dispatch {id}");
        let mut task = Task {
            path: state.join("dispatches").join(format!("{id}.json")),
            row,
        };
        let run = session(None, Some(&task_text), Some(title), 0, Some(&mut task));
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
        result = Some((task.row, run));
        Ok(id)
    };
    Relay::run_task(
        &scope,
        CodexTask {
            executable: &exe,
            launch: Box::new(launch),
        },
    )?;
    let (row, run) = result.context("missing Codex dispatch")?;
    let id = row["dispatch"].as_str().context("missing dispatch")?;
    let receipt = messages::history(&state, id)?
        .into_iter()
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
}

impl Task {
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
        Ok(cancelled)
    }

    pub(super) fn record_thread(&mut self, thread: Uuid) -> Result<()> {
        self.row["codexTask"]["threadId"] = json!(thread.to_string());
        self.save()
    }

    pub(super) fn record_turn(&mut self, turn: &str) -> Result<()> {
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
    drop(_lock);
    emit(&json!({"dispatch":id,"cancelRequested":true}))
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::workflow) enum Stop {
    Failed,
    MissingAnswer,
    Approval,
    Interaction,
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

pub(super) fn save_report(path: &Path, thread: &Value, turn: &str, title: &str) -> Result<()> {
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
    let mut out = File::create_new(path)?;
    writeln!(
        out,
        "{}",
        json!({"title": title, "threadId":thread["id"], "turnId":turn, "answer":answer})
    )?;
    Ok(out.sync_all()?)
}
