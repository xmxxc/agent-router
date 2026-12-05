//! Read the rollout held open by the worker in the signed bundled execution.
mod rollout;

use super::{assignment, backend, codex_rollout, messages::body_hash, valid_id};
use anyhow::{ensure, Context, Result};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read, Seek},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

const WINDOW: u64 = 512 * 1024;
const MAX_FDS: usize = 512;
const MAX_ROLLOUTS: usize = 8;

pub(super) fn max_turn() -> Duration {
    duration_setting("WFC_MAX_TURN_SECONDS", 3600)
}

pub(super) fn stall_after() -> Duration {
    duration_setting("WFC_ACTIVITY_AFTER", 300)
}

fn duration_setting(name: &str, default: u64) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .unwrap_or_else(|| Duration::from_secs(default))
}

pub(super) struct Observation {
    pub execution: String,
    pub generation: String,
    ticket: Value,
    binding: crate::bundled::RuntimeBinding,
    started_us: u64,
    sampled_us: u64,
    rollout: Option<Rollout>,
}

#[derive(Clone, Copy)]
pub(super) enum ReadMode {
    Poll,
    Status,
}

struct Rollout {
    owned: OwnedRollout,
    slice: rollout::Slice,
}

struct OwnedRollout {
    file: File,
    stamp: FileStamp,
    fd: PathBuf,
    session: Uuid,
}

impl OwnedRollout {
    fn current(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|meta| FileStamp::from(&meta) == self.stamp)
            && fs::metadata(&self.fd).is_ok_and(|meta| FileStamp::from(&meta) == self.stamp)
    }
}

#[derive(PartialEq, Eq)]
struct FileStamp(u64, u64, u64, i64, i64, i64, i64);

impl From<&Metadata> for FileStamp {
    fn from(meta: &Metadata) -> Self {
        Self(
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.mtime_nsec(),
        )
    }
}

#[derive(Serialize, Deserialize)]
enum TurnEvent {
    Active,
    Complete,
    Aborted,
    Unclassified,
    Error {
        code: String,
        category: String,
        status: Option<u16>,
    },
}

pub(super) struct Notice {
    pub fingerprint: String,
    pub kind: &'static str,
    pub message_type: &'static str,
    pub message: &'static str,
    pub fault: Value,
    pub evidence: Value,
}

impl Notice {
    fn new(
        fingerprint: String,
        kind: &'static str,
        message_type: &'static str,
        message: &'static str,
        category: &str,
        evidence: Value,
    ) -> Self {
        Self {
            fingerprint,
            kind,
            message_type,
            message,
            fault: json!({"category":category,"kind":kind,"diagnostic":message,
                "requiresDecision":!category.is_empty(),"evidence":evidence}),
            evidence,
        }
    }

    pub fn recovered(evidence: Value) -> Self {
        let fingerprint = format!(
            "{}:{}:{}",
            evidence["session"], evidence["turn"], evidence["offset"]
        );
        Self {
            fingerprint,
            kind: "runtime_recovered",
            message_type: "recovered",
            message: "Codex recorded new turn activity",
            fault: Value::Null,
            evidence,
        }
    }
}

fn turn_evidence(session: Uuid, id: &str, point: rollout::Point) -> Value {
    json!({"source":"codex_rollout","session":session.to_string(),"turn":id,
        "atMs":point.at / 1000,"offset":point.offset})
}

impl Observation {
    pub fn read(state: &Path, row: &Value, mode: ReadMode) -> Option<Self> {
        let ticket = target(state, row)?;
        let binding = crate::bundled::runtime_binding(state, ticket).ok()??;
        let started_us = round_started(row)?;
        let sampled_us = epoch_us(SystemTime::now())?;
        let rollout = if binding.state == crate::bundled::RuntimeState::Online {
            owned_rollout(state, row, ticket, &binding, started_us, mode)
        } else {
            None
        };
        if backend::close_blocks_callback(state, row).unwrap_or(true) || !binding.current() {
            return None;
        }
        Some(Self {
            execution: ticket["attempt"].as_str()?.to_owned(),
            generation: ticket["generation"].as_str()?.to_owned(),
            ticket: ticket.clone(),
            binding,
            started_us,
            sampled_us,
            rollout,
        })
    }

    pub fn status(&self, input_us: Option<u64>) -> Option<Value> {
        let (kind, message_type, fault) = match self.notice(max_turn(), stall_after(), input_us) {
            Some(notice) => (notice.kind, notice.message_type, notice.fault),
            None if self
                .rollout
                .as_ref()
                .is_some_and(|rollout| rollout.slice.incomplete()) =>
            {
                ("runtime_evidence_incomplete", "unknown", Value::Null)
            }
            None => return None,
        };
        Some(
            json!({"type":message_type,"kind":kind,"executionId":self.execution,
            "executionGeneration":self.generation,"fault":fault}),
        )
    }

    pub fn current(&self, state: &Path, row: &Value) -> bool {
        let Some(ticket) = target(state, row) else {
            return false;
        };
        *ticket == self.ticket
            && crate::bundled::runtime_binding(state, ticket)
                .is_ok_and(|binding| binding.as_ref() == Some(&self.binding))
            && self.rollout.as_ref().is_none_or(|rollout| rollout.owned.current())
    }

    pub fn activity(&self) -> Option<Value> {
        let rollout = self.rollout.as_ref()?;
        let activity = rollout.slice.activity()?;
        Some(turn_evidence(rollout.owned.session, &activity.id, activity.point))
    }

    pub fn save_cursor(&self, state: &Path) -> anyhow::Result<()> {
        if let Some(rollout) = &self.rollout {
            rollout.slice.save(state, &self.binding, &rollout.owned.file)?;
        }
        Ok(())
    }

    pub fn notice(&self, max: Duration, stall: Duration, input_us: Option<u64>) -> Option<Notice> {
        use crate::bundled::RuntimeState;
        match self.binding.state {
            RuntimeState::Exited => {
                return Some(Notice::new(
                    "verified-exit".into(),
                    "process_exit",
                    "exited",
                    "Bundled worker exited without a completion receipt",
                    "process_exited",
                    json!({"source":"bundled_cleanup"}),
                ))
            }
            RuntimeState::Disconnected => {
                return Some(Notice::new(
                    "runtime-disconnected".into(),
                    "backend_observation",
                    "unknown",
                    "Bundled runtime stopped while its worker was still alive",
                    "protocol_disconnected",
                    json!({"source":"bundled_process_identity"}),
                ))
            }
            RuntimeState::Online => {}
        }
        let started_us = self.started_us.max(input_us.unwrap_or_default());
        let bound = self.rollout.as_ref().and_then(|rollout| {
            let turn = rollout.slice.turn()?;
            (turn.started > self.started_us && turn.latest.at >= started_us)
                .then_some((rollout.owned.session, turn))
        });
        if let Some((session, turn)) = bound {
            if let TurnEvent::Error {
                code,
                category,
                status,
            } = &turn.event
            {
                let mut evidence = turn_evidence(session, &turn.id, turn.latest);
                evidence["code"] = json!(code);
                if let Some(status) = status {
                    evidence["httpStatus"] = json!(status);
                }
                return Some(Notice::new(
                    host_identity(category, code, *status),
                    "host_error",
                    "blocked",
                    "Codex recorded a terminal turn error",
                    category,
                    evidence,
                ));
            }
        }
        if let Some(deadline) = self.deadline(max, input_us) {
            return Some(deadline);
        }
        if let Some((session, turn)) = bound {
            let idle = self
                .sampled_us
                .saturating_sub(turn.progress.at.max(started_us));
            if matches!(turn.event, TurnEvent::Active)
                && !stall.is_zero()
                && Duration::from_micros(idle) >= stall
            {
                let mut evidence = turn_evidence(session, &turn.id, turn.latest);
                evidence["lastProgressAtMs"] = json!(turn.progress.at / 1000);
                evidence["progressOffset"] = json!(turn.progress.offset);
                return Some(Notice::new(
                    format!("{}:{}:{}", session, turn.id, turn.progress.offset),
                    "stall_timeout",
                    "stalled",
                    "An open Codex turn has no recent recorded progress",
                    "timeout",
                    evidence,
                ));
            }
        }
        None
    }
    pub fn deadline(&self, max: Duration, input_us: Option<u64>) -> Option<Notice> {
        if max.is_zero() || self.binding.state != crate::bundled::RuntimeState::Online {
            return None;
        }
        let started_us = self.started_us.max(input_us.unwrap_or_default());
        let elapsed = Duration::from_micros(self.sampled_us.checked_sub(started_us)?);
        if elapsed < max {
            return None;
        }
        Some(Notice::new(
            "deadline".into(),
            "turn_timeout",
            "unknown",
            "Worker exceeded the configured round deadline",
            "timeout",
            json!({"source":"round_deadline","startedAtMs":started_us / 1000,
                "timeoutMs":u64::try_from(max.as_millis()).ok()?}),
        ))
    }
}

pub(super) fn host_identity(category: &str, code: &str, status: Option<u16>) -> String {
    if category == "host_error" {
        format!("{code}:{status:?}")
    } else {
        category.to_owned()
    }
}

fn target<'a>(state: &Path, row: &'a Value) -> Option<&'a Value> {
    if row["host"] != "codex"
        || row["legacyArchived"] == true
        || !assignment::identified(row)
        || !row["publicationDiagnostic"].is_null()
        || assignment::input_unresolved(row)
        || assignment::unresolved_lifecycle(row).is_some()
        || assignment::resume_audit(row).is_some_and(|event| event["result"] != "accepted")
        || assignment::unresolved_handoff(row).is_some()
    {
        return None;
    }
    let ticket = backend::bundled_input_ticket(row).ok()?;
    let physical = backend::execution_row(row).ok()?;
    if ["dispatch", "round", "attempt"]
        .iter()
        .any(|&key| row["create"][key] != physical[key])
    {
        return None;
    }
    (!backend::close_blocks_callback(state, row).ok()?).then_some(ticket)
}

fn round_started(row: &Value) -> Option<u64> {
    let round = row["rounds"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|round| round["round"] == row["round"] && round["attempt"] == row["attempt"]);
    if round.is_some_and(|round| {
        matches!(
            round["state"].as_str(),
            Some("completed" | "cancelled" | "failed")
        )
    }) {
        return None;
    }
    if round.is_none() && row["round"] != 1 {
        return None;
    }
    let created = round
        .map_or(&row["created"], |round| &round["created"])
        .as_f64()?;
    let created = Duration::try_from_secs_f64(created).ok()?;
    created.as_micros().try_into().ok()
}

pub(super) fn last_accepted_input(row: &Value, history: &[Value]) -> Option<u64> {
    history
        .iter()
        .filter(|message| {
            message["attempt"] == row["attempt"]
                && message["round"] == row["round"]
                && (message["type"] == "nudge"
                    || (message["type"] == "reply" && message["inputResult"] == "accepted"))
        })
        .filter_map(|message| parse_timestamp_us(message["at"].as_str()?))
        .max()
}

fn parse_timestamp_us(value: &str) -> Option<u64> {
    DateTime::parse_from_rfc3339(value)
        .ok()?
        .timestamp_micros()
        .try_into()
        .ok()
}

fn epoch_us(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()?
        .as_micros()
        .try_into()
        .ok()
}

fn owned_rollout(
    state: &Path,
    row: &Value,
    ticket: &Value,
    binding: &crate::bundled::RuntimeBinding,
    started_us: u64,
    mode: ReadMode,
) -> Option<Rollout> {
    let mut owned = find_owned_rollout(row, binding, false)?;
    let dispatch = row["dispatch"].as_str().filter(|id| valid_id(id))?;
    let identity = body_hash(
        &json!([
            dispatch, row["round"], row["attempt"], started_us,
            ticket["generation"], owned.session.to_string(), owned.stamp.0, owned.stamp.1
        ])
        .to_string(),
    );
    let slice = rollout::Slice::read(
        state.join(format!("runtime-rollout-{dispatch}.json")),
        identity,
        binding,
        &mut owned.file,
        owned.stamp.2,
        started_us,
        mode,
    )?;
    owned.current().then_some(Rollout { owned, slice })
}

fn find_owned_rollout(
    row: &Value,
    binding: &crate::bundled::RuntimeBinding,
    recovery: bool,
) -> Option<OwnedRollout> {
    let grant = super::workstation::on_row(row).ok()?;
    let pid = binding.rollout_pid(grant.is_some())?;
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let home = Path::new(row["codexHome"].as_str()?);
    if !home.is_absolute() {
        return None;
    }
    let (sessions, scoped) = if let Some(grant) = grant {
        let expected = grant.runtime().join("codex");
        if home != expected {
            return None;
        }
        (expected.join("sessions"), Some(grant.sessions().ok()?))
    } else {
        let sessions = home.canonicalize().ok()?.join("sessions");
        if sessions.canonicalize().ok()? != sessions {
            return None;
        }
        (sessions, None)
    };
    let known = if row["hostSession"].is_null() {
        None
    } else {
        Some(Uuid::parse_str(row["hostSession"].as_str()?).ok()?)
    };
    let cwd = row["cwd"].as_str()?;
    let mut found = None;
    let mut candidates = 0;
    for (index, entry) in fs::read_dir(proc.join("fd")).ok()?.enumerate() {
        if index >= MAX_FDS {
            return None;
        }
        let entry = entry.ok()?;
        let fd = entry.path();
        let Ok(path) = fs::read_link(&fd) else {
            continue;
        };
        if !path.starts_with(&sessions) {
            continue;
        }
        let Some(session) = codex_rollout::id(&path) else {
            continue;
        };
        if !writable_fd(&proc, &entry.file_name()) {
            continue;
        }
        if known.is_some_and(|id| id != session) {
            if recovery {
                return None;
            }
            continue;
        }
        // Pin the descriptor's inode before opening for reading. O_PATH cannot
        // open a device or block on a pipe, even if the worker reuses the fd.
        let Ok(pinned) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&fd)
        else {
            if recovery {
                return None;
            }
            continue;
        };
        let meta = pinned.metadata().ok()?;
        let named = if let Some(root) = &scoped {
            super::workstation::paths::child(root, path.strip_prefix(&sessions).ok()?)
                .and_then(|file| Ok(file.metadata()?)).ok()
        } else {
            fs::symlink_metadata(&path).ok()
        };
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != unsafe { libc::geteuid() }
            || fs::read_link(&fd).ok().as_ref() != Some(&path)
            || named.is_none_or(|named| named.dev() != meta.dev() || named.ino() != meta.ino())
        {
            if recovery {
                return None;
            }
            continue;
        }
        let stamp = FileStamp::from(&meta);
        if found.as_ref().is_some_and(|prior: &OwnedRollout| prior.stamp == stamp) {
            continue;
        }
        candidates += 1;
        if candidates > MAX_ROLLOUTS {
            return None;
        }
        let file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd())).ok()?;
        let brief = if known.is_some() && !recovery {
            None
        } else {
            Some(row["codexBriefHash"].as_str()?)
        };
        if !codex_rollout::opening_matches(&file, WINDOW, session, cwd, brief, false).ok()? {
            if recovery {
                return None;
            }
            continue;
        }
        // Multiple matching writers give no unique binding, even if one has
        // no parseable turn yet.
        if found.is_some() {
            return None;
        }
        found = Some(OwnedRollout { file, stamp, session, fd });
    }
    let owned = found?;
    owned.current().then_some(owned)
}

/// Proof from the writer named by the signed native ticket. Both the original
/// opening and the live descriptor must bind to the same conversation.
pub(super) struct DraftHistory {
    binding: crate::bundled::RuntimeBinding,
    rollout: OwnedRollout,
    transcript: Vec<DraftEntry>,
}

impl DraftHistory {
    pub(super) fn read(state: &Path, row: &Value, ticket: &Value, reminder: &str) -> Result<Self> {
        let binding = crate::bundled::runtime_binding(state, ticket)?
            .filter(|binding| binding.state == crate::bundled::RuntimeState::Online)
            .context("could not verify the live Codex execution")?;
        let mut rollout = find_owned_rollout(row, &binding, true)
            .context("could not verify the original live Codex rollout")?;
        let bytes = rollout.stamp.2;
        rollout.file.rewind()?;
        let transcript = read_draft_history(&mut rollout.file, bytes, reminder)?;
        let proof = Self { binding, rollout, transcript };
        proof.recheck(row)?;
        Ok(proof)
    }

    // The caller also holds the native input lock by the time it writes.
    pub(super) fn recheck(&self, row: &Value) -> Result<()> {
        ensure!(
            self.binding.current() && self.rollout.current()
                && find_owned_rollout(row, &self.binding, true).is_some_and(|current| {
                    current.session == self.rollout.session && current.stamp == self.rollout.stamp
                }),
            "the original Codex rollout changed during draft recovery"
        );
        Ok(())
    }

    pub(super) fn matches_viewport(&self, rows: &[&str]) -> bool {
        matches_draft_viewport(&self.transcript, rows)
    }
}

#[derive(PartialEq, Eq)]
struct DraftEntry {
    assistant: bool,
    text: String,
}

fn matches_draft_viewport(transcript: &[DraftEntry], rows: &[&str]) -> bool {
    // A few stock acknowledgments can be identical across conversations.
    if !transcript.last().is_some_and(|entry| {
        let text = entry.text.trim();
        entry.assistant && text.strip_prefix("• ").unwrap_or(text).chars().take(32).count() == 32
    }) {
        return false;
    }
    let rows: Vec<_> = rows.iter().copied().filter(|row| !row.is_empty()).collect();
    let mut remaining = rows.as_slice();
    let mut newest = None;
    let mut distinct = false;
    // The last visible entry must be the complete newest response. Every
    // material row must agree in order, with clipping allowed at the top.
    // Only exact plain-text rendering is supported. Other layouts fail closed.
    for entry in transcript.iter().rev() {
        if remaining.is_empty() {
            return distinct;
        }
        let end = remaining.len();
        let mut lines = entry
            .text
            .lines()
            .rev()
            .map(|line| line.trim_end_matches(' '))
            .filter(|line| !line.is_empty())
            .peekable();
        if lines.peek().is_none() {
            return false;
        }
        while let Some(line) = lines.next() {
            let Some((&row, rest)) = remaining.split_last() else {
                return distinct;
            };
            remaining = rest;
            let matched = if lines.peek().is_some() {
                row.strip_prefix("  ") == Some(line)
            } else if entry.assistant {
                row.strip_prefix("• ") == Some(line) || (line.starts_with("• ") && row == line)
            } else {
                row.strip_prefix(['›', '»']).and_then(|body| body.strip_prefix(' ')) == Some(line)
            };
            if !matched {
                return false;
            }
        }
        // A cropped or repeated response alone cannot identify the transcript.
        let shown = &rows[remaining.len()..end];
        if let Some(newest) = newest {
            distinct |= shown != newest;
        } else {
            newest = Some(shown);
        }
    }
    distinct && remaining.is_empty()
}

fn read_draft_history(file: impl Read, bytes: u64, reminder: &str) -> Result<Vec<DraftEntry>> {
    const MAX_HISTORY: u64 = 32 * 1024 * 1024;
    const MAX_RECORD: u64 = 4 * 1024 * 1024;
    ensure!(bytes <= MAX_HISTORY, "Codex rollout exceeds the draft recovery read limit");
    let mut reader = BufReader::new(file).take(bytes);
    let mut line = Vec::new();
    let mut transcript = Vec::new();
    let mut previous_event = None;
    while reader.limit() > 0 {
        line.clear();
        (&mut reader).take(MAX_RECORD + 1).read_until(b'\n', &mut line)?;
        let record = codex_rollout::record(&line)
            .filter(|_| line.len() as u64 <= MAX_RECORD)
            .context("Codex rollout has an incomplete or unreadable record")?;
        let payload = &record["payload"];
        let (assistant, event, text) = match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("event_msg"), Some("user_message" | "agent_message")) => (
                payload["type"] == "agent_message",
                true,
                payload["message"].as_str().context("invalid Codex message")?.to_owned(),
            ),
            (Some("response_item"), Some("message")) => {
                let (assistant, kind) = match payload["role"].as_str() {
                    Some("assistant") => (true, "output_text"),
                    Some("user") => (false, "input_text"),
                    _ => {
                        previous_event = None;
                        continue;
                    }
                };
                let parts = payload["content"].as_array().context("invalid Codex message content")?;
                let mut text = String::new();
                let mut plain = true;
                for part in parts {
                    if part["type"] == kind {
                        let part = part["text"].as_str().context("invalid Codex message text")?;
                        ensure!(
                            assistant || part != reminder,
                            "the nudge already occurs in the original Codex rollout"
                        );
                        text.push_str(part);
                    } else if !assistant && part["type"] == "input_image" {
                        // An image cannot attest to any corresponding text-only viewport row.
                        plain = false;
                    } else {
                        anyhow::bail!("unsupported Codex message content");
                    }
                }
                if !plain {
                    ensure!(text != reminder, "the nudge already occurs in the original Codex rollout");
                    text.clear();
                }
                (assistant, false, text)
            }
            _ => {
                previous_event = None;
                continue;
            }
        };
        if !assistant {
            ensure!(
                text != reminder,
                "the nudge already occurs in the original Codex rollout"
            );
        }
        let entry = DraftEntry { assistant, text };
        // Coalesce adjacent copies from the two representations. Preserve
        // repeated messages across other records or within one representation.
        if previous_event == Some(!event) && transcript.last() == Some(&entry) {
            previous_event = None;
        } else {
            transcript.push(entry);
            previous_event = Some(event);
        }
    }
    ensure!(
        transcript.last().is_some_and(|entry| entry.assistant),
        "Codex rollout has no recent response to match to the viewport"
    );
    Ok(transcript)
}

#[cfg(test)]
#[test]
fn draft_recovery_requires_complete_history_without_the_nudge() -> Result<()> {
    let nudge = "[router] Message from the controller: check resumed task";
    let line = |message| json!({"type":"event_msg","payload":{"type":"user_message","message":message}});
    let reply = |text| json!({"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":text}]}});
    let response = json!({"type":"event_msg","payload":{"type":"agent_message","message":"resumed turn response"}});
    let (start, end) = nudge.split_at("[router] ".len());
    let with_image = json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
        {"type":"input_text","text":start}, {"type":"input_image"}, {"type":"input_text","text":end}
    ]}});
    for (suffix, absent) in [
        (String::new(), true),
        (format!("{}\n{}\n", line("opening"), reply("unrelated")), false),
        (format!("{}\n", line(nudge)), false),
        (format!("{}\n", reply(nudge)), false),
        (format!("{with_image}\n{response}\n"), false),
        (format!("{}", line("unrelated")), false),
        (String::from("broken\n"), false),
    ] {
        let history = format!("{}\n{response}\n{suffix}", line("original"));
        assert_eq!(
            read_draft_history(history.as_bytes(), history.len() as u64, nudge).is_ok(),
            absent
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn draft_recovery_matches_the_entire_latest_viewport() -> Result<()> {
    let old = "An earlier distinct reply";
    let common = "These verification steps are identical across projects.";
    let first = "The original task completed.";
    let last = "The original artifact is ready.";
    let response = format!("{first}\n{common}\n{last}");
    let item = |parts: Vec<&str>| json!({"type":"response_item","payload":{
        "type":"message","role":"assistant","content":parts.into_iter()
            .map(|text| json!({"type":"output_text","text":text})).collect::<Vec<_>>()
    }});
    let event = |text: &str| json!({"type":"event_msg","payload":{"type":"agent_message","message":text}});
    let (head, tail) = response.split_at(first.len());
    let first = format!("• {first}");
    let middle = format!("  {common}");
    let last = format!("  {last}");
    for both_shapes in [false, true] {
        let mut history = format!("{}\n{}\n", item(vec![old]), item(vec![head, tail]));
        if both_shapes {
            history.push_str(&format!("{}\n", event(&response)));
        }
        let proof = read_draft_history(history.as_bytes(), history.len() as u64, "reminder")?;
        let old = format!("• {old}");
        assert!(matches_draft_viewport(&proof, &[&old, "", &first, &middle, &last, ""]));
        for wrong in [
            vec!["• Other opening", "• Other reply", &middle, "  Other result"],
            vec![&old, &first, &middle],
            vec!["• Other opening", &first, &middle, &last],
            vec![&old, &first, &middle, &last, "• Different newest response"],
            vec![&first, &middle, &last],
        ] {
            assert!(!matches_draft_viewport(&proof, &wrong));
        }
        history.push_str(&format!("{}\n", item(vec!["A newer response in the signed rollout"])));
        let advanced = read_draft_history(history.as_bytes(), history.len() as u64, "reminder")?;
        assert!(!matches_draft_viewport(&advanced, &[&old, &first, &middle, &last]));
    }
    let generic = format!("{}\n{}\n", event("Sure"), event("Done"));
    let transcript = read_draft_history(generic.as_bytes(), generic.len() as u64, "reminder")?;
    assert!(!matches_draft_viewport(&transcript, &["• Sure", "• Done"]));
    Ok(())
}

fn writable_fd(proc: &Path, name: &std::ffi::OsStr) -> bool {
    let Ok(file) = File::open(proc.join("fdinfo").join(name)) else {
        return false;
    };
    let mut info = String::new();
    file.take(1024).read_to_string(&mut info).is_ok()
        && info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok())
            .is_some_and(|flags| {
                flags & libc::O_ACCMODE as u32 != 0 && flags & libc::O_APPEND as u32 != 0
            })
}

fn classify(info: &Value) -> TurnEvent {
    let (code, status, object) = if let Some(code) = info.as_str() {
        (code, None, false)
    } else if let Some(fields) = info.as_object().filter(|fields| fields.len() == 1) {
        let (code, fields) = fields.iter().next().unwrap();
        let Some(fields) = fields.as_object() else {
            return TurnEvent::Unclassified;
        };
        let status = match fields.get("http_status_code") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64().filter(|code| (100..=599).contains(code)) {
                Some(code) => Some(code as u16),
                None => return TurnEvent::Unclassified,
            },
        };
        (code.as_str(), status, true)
    } else {
        return TurnEvent::Unclassified;
    };
    let (code, category) = match (code, object) {
        ("usage_limit_exceeded", false) => ("usage_limit_exceeded", "quota"),
        ("session_budget_exceeded", false) => ("session_budget_exceeded", "quota"),
        ("rate_limit_exceeded", false) => ("rate_limit_exceeded", "rate_limited"),
        ("unauthorized", false) => ("unauthorized", "authentication"),
        ("sandbox_error", false) => ("sandbox_error", "permission_denied"),
        ("response_stream_disconnected", true) => {
            ("response_stream_disconnected", "protocol_disconnected")
        }
        ("response_stream_connection_failed", true) => {
            ("response_stream_connection_failed", "protocol_disconnected")
        }
        ("http_connection_failed", true) => ("http_connection_failed", "protocol_disconnected"),
        ("response_too_many_failed_attempts", true) => {
            ("response_too_many_failed_attempts", "host_error")
        }
        ("internal_server_error", false) => ("internal_server_error", "host_error"),
        ("server_overloaded", false) => ("server_overloaded", "host_error"),
        ("context_window_exceeded", false) => ("context_window_exceeded", "host_error"),
        ("bad_request", false) => ("bad_request", "host_error"),
        ("invalid_prompt", false) => ("invalid_prompt", "host_error"),
        ("model_not_found", false) => ("model_not_found", "host_error"),
        ("flex_unavailable", false) => ("flex_unavailable", "host_error"),
        ("policy_capacity_unavailable", false) => {
            ("policy_capacity_unavailable", "policy_rejected")
        }
        ("inference_hook_denied", false) => ("inference_hook_denied", "policy_rejected"),
        ("cyber_policy", false) => ("cyber_policy", "policy_rejected"),
        ("bio_policy", false) => ("bio_policy", "policy_rejected"),
        ("misalignment_policy_violation", false) => {
            ("misalignment_policy_violation", "policy_rejected")
        }
        ("too_many_denials", false) => ("too_many_denials", "policy_rejected"),
        ("other", false) => ("other", "host_error"),
        _ => return TurnEvent::Unclassified,
    };
    TurnEvent::Error {
        code: code.to_owned(),
        category: category.to_owned(),
        status,
    }
}
