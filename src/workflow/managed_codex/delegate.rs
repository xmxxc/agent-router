//! Foreground one-shot supervision for Desktop shells that cannot detach.
//! The worker owns the native thread and issues done only after clean shutdown.
use super::{controller, emit, executable, session, valid_title, writable_state_dir, USAGE};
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
    ffi::{OsStr, OsString},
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
    let mut result = None;
    let launch = || {
        let worker = [
            env::current_exe()?.into_os_string(),
            OsString::from("--windows-codex-worker"),
            title.into(),
        ];
        eprintln!("wfc codex relay ready, scope {scope}");
        let row = Dispatch {
            role: Some("codex"),
            host: None,
            task,
            cwd: &cwd,
            report: Some(&report),
            scope: Some(&scope),
            owner_token: None,
            worker: &worker,
        }
        .run()?;
        let id = row["dispatch"]
            .as_str()
            .context("missing dispatch")?
            .to_owned();
        eprintln!("wfc codex dispatch {id}, waiting for delivery");
        result = Some(row);
        Ok(id)
    };
    Relay::run_task(
        &scope,
        CodexTask {
            executable: &exe,
            launch: Box::new(launch),
        },
    )?;
    let row = result.context("missing Codex dispatch")?;
    let id = row["dispatch"].as_str().context("missing dispatch")?;
    let receipt = messages::history(&state, id)?
        .into_iter()
        .find(|m| m["type"] == "done" && m["attempt"] == row["attempt"] && m["delivered"] == true)
        .context("no matching delivered receipt")?;
    let saved: Value = serde_json::from_reader(File::open(&report)?)?;
    emit(
        &json!({"title":title, "threadId":saved["threadId"],"turnId":saved["turnId"],
        "dispatch":id,"scope":scope,"report":report,"messageId":receipt["messageId"],
        "state":receipt["state"]}),
    )
}

pub(crate) fn worker(title: &OsStr) -> Result<()> {
    controller::require_controller("codex")?;
    let title = valid_title(title.to_str().context("invalid task title")?)?;
    let attempt = env::var("WFC_ATTEMPT")?;
    let task = fs::read_to_string(env::var("WFC_TASK")?)?;
    ensure!(!task.trim().is_empty(), "empty Codex task");
    let report = env::var("WFC_REPORT")?;
    session(None, Some(&task), Some(title), 0, Some(Path::new(&report)))?;
    let args = ["--report", &report, "--attempt", &attempt].map(OsString::from);
    Done::parse(&args)?.run()?;
    Ok(())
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
        .context("no final Codex answer, check the native thread")?;
    let mut out = File::create_new(path)?;
    writeln!(
        out,
        "{}",
        json!({"title": title, "threadId":thread["id"], "turnId":turn, "answer":answer})
    )?;
    Ok(out.sync_all()?)
}
