//! Recover Windows stop notices from the bundled runtime or a native Codex
//! task, using the execution identity and the current assignment generation.
use super::{generations::Generations, Assignment, Inbox, Message, MessageKind};
use crate::workflow::{backend::windows, valid_id};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Map};
use std::{fs, path::Path};

pub(in crate::workflow) fn publish_windows_stop(state: &Path, dispatch: &str) -> Result<()> {
    Inbox::open(state)?.publish_stop(dispatch, None)
}

// The runtime normally publishes immediately. Recover a bounded number of
// records per pass if it died between recording cleanup and saving the Inbox.
#[derive(Default)]
pub(super) struct Watch {
    entries: Option<fs::ReadDir>,
}

impl Watch {
    pub(super) fn in_progress(&self) -> bool {
        self.entries.is_some()
    }

    pub(super) fn recover(
        &mut self,
        inbox: &mut Inbox,
        dispatch: Option<&str>,
        scope: Option<&str>,
    ) -> Result<()> {
        if let Some(id) = dispatch {
            return inbox.publish_stop(id, scope);
        }
        if self.entries.is_none() {
            self.entries = fs::read_dir(inbox.dir.join("dispatches")).ok();
        }
        for _ in 0..16 {
            let Some(entry) = self.entries.as_mut().and_then(Iterator::next) else {
                self.entries = None;
                break;
            };
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) {
                if valid_id(id) {
                    inbox.publish_stop(id, scope)?;
                }
            }
        }
        Ok(())
    }
}

impl Inbox {
    fn publish_stop(&mut self, id: &str, scope: Option<&str>) -> Result<()> {
        let dir = self.dir.join("dispatches");
        let generations = Generations::read(&dir, id);
        let Some(row) = generations.assigned() else {
            return Ok(());
        };
        if row["dispatch"] != id
            || row["legacyArchived"] == true
            || !row["controllerOwner"].is_null()
            || scope.is_some_and(|scope| row["scope"] != scope)
        {
            return Ok(());
        }
        let native = crate::workflow::managed_codex::stop(row);
        let opencode = if native.is_none() {
            windows::opencode_exit(&self.dir, row)
        } else {
            None
        };
        if native.is_none() && opencode.is_none() {
            return Ok(());
        }
        let Ok(assignment) = Assignment::deserialize(row) else {
            return Ok(());
        };
        let worker = assignment.worker;
        if worker.refusal(&generations.message_boundary()).is_some() {
            return Ok(());
        }
        let key = format!(
            "runtime:{id}:{}:{}:windows-stop:{}",
            worker.round,
            worker.attempt,
            row["windowsExecution"].as_str().unwrap_or("codex")
        );
        if self.prior(id, &key).is_some()
            || self.messages.iter().any(|m| {
                m.worker == worker && matches!(m.kind(), MessageKind::Done | MessageKind::Reclaimed)
            })
            || !generations.stamps().current(&dir, id)
        {
            return Ok(());
        }
        if let Some(stop) = native {
            self.stage_withdrawal(&worker, "Codex task is no longer accepting answers")?;
            let (tag, kind, detail) = stop.detail();
            let task = &row["codexTask"];
            let evidence = json!({"source":"codex_app_server","threadId":task["threadId"],
                "turnId":task["turnId"],"supervisor":task["process"]});
            let mut message = Message::new(self.next_id()?, worker, Some(key));
            message.additional_fields = Map::from_iter([
                ("type".into(), json!(tag)),
                ("kind".into(), json!(kind)),
                ("host".into(), json!("codex")),
                ("message".into(), json!(detail)),
                (
                    "fault".into(),
                    json!({"category":kind,"kind":kind,"diagnostic":detail,
                    "requiresDecision":true,"evidence":evidence}),
                ),
                ("runtimeEvidence".into(), evidence),
                ("executionId".into(), row["attempt"].clone()),
            ]);
            message.mark_parked(row);
            self.publish(message)?;
            return Ok(());
        }
        let Some(stop) = opencode else { return Ok(()) };
        // A normal question keeps the supervisor alive. Confirmed cleanup
        // means there is no process left that could start an answer.
        self.stage_withdrawal(&worker, "WFC supervisor exited before starting the answer")?;
        let mut evidence = json!({"source":"windows_bundled","session":row["hostSession"]});
        let (tag, kind, category, detail) = match stop {
            windows::OpenCodeStop::Turn(0) => {
                evidence["exitCode"] = json!(0);
                (
                    "blocked",
                    "turn_stopped",
                    "missing_report",
                    "OpenCode ended its turn without a completion receipt. Check the session.",
                )
            }
            windows::OpenCodeStop::Turn(code) => {
                evidence["exitCode"] = json!(code);
                (
                    "exited",
                    "process_exit",
                    "process_exited",
                    "OpenCode exited with a nonzero code without a completion receipt.",
                )
            }
            windows::OpenCodeStop::SupervisorLost(code) => {
                evidence["supervisorExitCode"] = json!(code);
                (
                    "unknown",
                    "supervisor_lost",
                    "supervisor_lost",
                    windows::SUPERVISOR_LOST,
                )
            }
        };
        let mut message = Message::new(self.next_id()?, worker, Some(key));
        message.report = assignment.report;
        message.additional_fields = Map::from_iter([
            ("type".into(), json!(tag)),
            ("kind".into(), json!(kind)),
            ("host".into(), json!("opencode")),
            ("message".into(), json!(detail)),
            (
                "fault".into(),
                json!({"category":category,"kind":kind,"diagnostic":detail,
                "requiresDecision":true,"evidence":evidence}),
            ),
            ("runtimeEvidence".into(), evidence),
            ("executionId".into(), row["attempt"].clone()),
            (
                "executionGeneration".into(),
                row["windowsExecution"].clone(),
            ),
        ]);
        self.publish(message)?;
        Ok(())
    }
}
