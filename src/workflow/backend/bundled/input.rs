//! Ordinary Codex input on the current PTY and input sequence.
use super::{close_blocks_callback, registered_ticket};
use crate::{bundled::InputSession, workflow::controller::ControllerError};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{path::Path, thread::sleep, time::Duration};
use wfc_herdr::{classify_reply_capture, matches_single_line_draft, reply_input_paused, ReplyBox};

const CODEX_PASTE_SETTLE: Duration = Duration::from_millis(500);
pub(in crate::workflow) const APPENDED_USER_ENTRY: &str = "bundled-appended-user-entry";
pub(in crate::workflow) const ENTER_NOT_SENT: &str = "enter-not-sent";

struct Composer {
    visible: String,
    composer: ReplyBox,
    sequence: u64,
    dimensions: (u64, u64),
}

#[derive(Clone, Copy)]
enum Submission {
    Reply,
    Nudge { earlier_reminders: usize },
    Continue,
}

fn observe(session: &InputSession) -> Result<Composer> {
    let answer = session.read()?;
    let capture = answer["data"]["styled"]
        .as_str()
        .context("bundled runtime did not return viewport styles")?;
    let (visible, composer) = classify_reply_capture("codex", capture)
        .context("could not classify the current Codex viewport")?;
    let sequence = answer["last_input"]
        .as_u64()
        .context("missing bundled input sequence")?;
    let dimensions = (
        answer["data"]["cols"]
            .as_u64()
            .context("missing viewport width")?,
        answer["data"]["rows"]
            .as_u64()
            .context("missing viewport height")?,
    );
    Ok(Composer {
        visible,
        composer,
        sequence,
        dimensions,
    })
}

fn rows(viewport: &str) -> Vec<&str> {
    viewport
        .lines()
        .map(|line| line.trim_end_matches(' '))
        .collect()
}

fn prompt_row(rows: &[&str]) -> Option<usize> {
    rows.iter().rposition(|row| {
        row.strip_prefix(['›', '»'])
            .is_some_and(|body| body.is_empty() || body.starts_with(' '))
    })
}

fn history(viewport: &str) -> Option<Vec<&str>> {
    let mut rows = rows(viewport);
    let composer = prompt_row(&rows)?;
    rows.truncate(composer);
    let first = rows.iter().position(|row| !row.is_empty())?;
    rows.drain(..first);
    Some(rows)
}

// Codex can wrap within a word or elide one space at the row boundary.
// The expected input remains a single line, including its exact whitespace.
fn matches_wrapped_entry<T: AsRef<str>>(rows: &[T], text: &str) -> Option<()> {
    let (first, rest) = rows.split_first()?;
    let first = first
        .as_ref()
        .strip_prefix(['›', '»'])?
        .strip_prefix(' ')
        .filter(|body| !body.is_empty())?;
    let mut remaining = text.strip_prefix(first)?;
    for row in rest {
        let body = row
            .as_ref()
            .strip_prefix("  ")
            .filter(|body| !body.is_empty())?;
        remaining = remaining
            .strip_prefix(body)
            .or_else(|| remaining.strip_prefix(' ')?.strip_prefix(body))?;
    }
    remaining.is_empty().then_some(())
}

fn complete_user_entry(rows: &[&str], text: &str) -> Option<()> {
    rows.first()?.strip_prefix(['›', '»'])?;
    matches_wrapped_entry(&rows[..rows.iter().position(|row| row.is_empty())?], text)
}

fn added_history<'a>(before: &[&str], after: &'a [&'a str]) -> Option<&'a [&'a str]> {
    // A scroll can only discard a prefix. Require a unique alignment whose
    // surviving rows still reach the old end of the transcript.
    let mut overlaps = (1..=before.len().min(after.len()))
        .map(|length| &before[before.len() - length..])
        .filter(|retained| after.starts_with(retained));
    let retained = overlaps.next()?;
    if overlaps.next().is_some() {
        return None;
    }
    if retained.len() < before.len() {
        // A single nonblank line or a run of identical lines cannot establish
        // a scroll boundary. The retained block must also identify one place
        // in the earlier viewport.
        let first = retained.iter().find(|row| !row.is_empty())?;
        if !retained.iter().any(|row| !row.is_empty() && row != first)
            || before
                .windows(retained.len())
                .filter(|rows| *rows == retained)
                .count()
                != 1
        {
            return None;
        }
    }
    Some(&after[retained.len()..])
}

fn appended_user_entry(before: &[&str], after: &[&str], text: &str) -> Option<()> {
    let added = added_history(before, after)?;
    let discarded = before.len() - (after.len() - added.len());
    if (0..discarded).any(|start| complete_user_entry(&before[start..], text).is_some()) {
        return None;
    }
    let first = added.iter().position(|row| !row.is_empty())?;
    complete_user_entry(&added[first..], text)?;
    if reply_input_paused("", &added.join("\n")) {
        return None;
    }
    let later_entry = |start| {
        let rest = &added[start..];
        let end = rest
            .iter()
            .position(|row| row.is_empty())
            .unwrap_or(rest.len());
        // A second visible match near the bottom may lack its final separator.
        matches_wrapped_entry(&rest[..end], text).is_some()
            || rest[0]
                .strip_prefix(['›', '»'])
                .and_then(|row| row.strip_prefix(' '))
                == Some(text)
    };
    (!(first + 1..added.len()).any(later_entry)).then_some(())
}

fn enter_not_sent(diagnostic: impl Into<String>) -> Value {
    json!({"result": ENTER_NOT_SENT, "diagnostic": diagnostic.into()})
}

pub(in crate::workflow) fn submit_reply(
    state: &Path,
    row: &Value,
    text: &str,
    begin: &mut impl FnMut(bool) -> Result<()>,
    check_write: impl Fn() -> Result<()>,
) -> Result<Value> {
    submit(
        state,
        row,
        text,
        Submission::Reply,
        begin,
        check_write,
        || {},
    )
}

pub(in crate::workflow) fn submit_nudge(
    state: &Path,
    row: &Value,
    text: &str,
    earlier_reminders: usize,
    prepare: impl FnMut() -> Result<()>,
    check_write: impl Fn() -> Result<()>,
) -> (Result<Value>, bool) {
    submit_worker_input(
        state,
        row,
        text,
        Submission::Nudge { earlier_reminders },
        prepare,
        check_write,
    )
}

pub(in crate::workflow) fn submit_continue(
    state: &Path,
    row: &Value,
    text: &str,
    prepare: impl FnMut() -> Result<()>,
    check_write: impl Fn() -> Result<()>,
) -> (Result<Value>, bool) {
    submit_worker_input(state, row, text, Submission::Continue, prepare, check_write)
}

fn submit_worker_input(
    state: &Path,
    row: &Value,
    text: &str,
    submission: Submission,
    mut prepare: impl FnMut() -> Result<()>,
    check_write: impl Fn() -> Result<()>,
) -> (Result<Value>, bool) {
    let mut prepared = false;
    let mut first_frame_may_have_written = false;
    let answer = submit(
        state,
        row,
        text,
        submission,
        &mut |_| {
            prepare()?;
            prepared = true;
            Ok(())
        },
        check_write,
        || first_frame_may_have_written = true,
    );
    let answer = match answer {
        Err(error) if !prepared && !error.is::<ControllerError>() => {
            Ok(json!({"result":"definitely-not-sent","diagnostic":format!("{error:#}")}))
        }
        answer => answer,
    };
    (answer, first_frame_may_have_written)
}

// The caller owns scope and execution locks. Begin revalidates the original
// ledger claim, execution and current owner before each frame.
fn submit(
    state: &Path,
    row: &Value,
    text: &str,
    submission: Submission,
    begin: &mut impl FnMut(bool) -> Result<()>,
    check_write: impl Fn() -> Result<()>,
    mark_possible_write: impl FnOnce(),
) -> Result<Value> {
    let operation = match submission {
        Submission::Reply => "reply",
        Submission::Nudge { .. } => "nudge",
        Submission::Continue => "continue",
    };
    ensure!(
        row["host"] == "codex",
        "bundled {operation} currently requires Codex"
    );
    ensure!(
        !text.is_empty() && !text.chars().any(char::is_control),
        "invalid bundled {operation} text"
    );
    let create = &row["create"];
    let ticket = registered_ticket(row)?;
    ensure!(
        !close_blocks_callback(state, row)?,
        "bundled {operation} requires the registered current writable execution"
    );
    let session = InputSession::open(state, ticket, &create["identity"])?;
    let before = observe(&session)?;
    ensure!(
        matches!(before.composer, ReplyBox::Empty)
            && !reply_input_paused(&before.visible, &before.visible),
        "Codex does not show a verified empty writable composer"
    );
    let baseline = history(&before.visible).context("Codex has no stable visible transcript")?;
    if let Submission::Nudge { earlier_reminders } = submission {
        ensure!(
            (0..baseline.len())
                .filter(|&start| complete_user_entry(&baseline[start..], text).is_some())
                .count()
                >= earlier_reminders,
            "a prior matching reminder is outside the bundled viewport"
        );
    }

    begin(true)?;
    let ready = match observe(&session) {
        Ok(ready)
            if matches!(ready.composer, ReplyBox::Empty)
                && ready.sequence == before.sequence
                && ready.dimensions == before.dimensions
                && history(&ready.visible).as_ref() == Some(&baseline)
                && !reply_input_paused(&before.visible, &ready.visible) =>
        {
            ready
        }
        _ => {
            return Ok(json!({"result":"definitely-not-sent",
            "diagnostic":"Codex composer changed before text was sent"}))
        }
    };
    let paste = format!("\x1b[200~{text}\x1b[201~");
    let (pasted, may_have_written) = session.input(ready.sequence, &paste, &check_write);
    if may_have_written {
        mark_possible_write();
    }
    let pasted = match pasted {
        Ok(pasted) => pasted,
        Err(error) if error.is::<ControllerError>() => return Err(error),
        Err(error) => {
            return Ok(json!({"result":"definitely-not-sent","diagnostic":format!("{error:#}")}));
        }
    };
    if pasted["result"] != "accepted" {
        if may_have_written && pasted["result"] == "uncertain" {
            return Ok(enter_not_sent(
                "bundled runtime did not confirm the paste; the draft may remain",
            ));
        }
        return Ok(pasted);
    }

    // The ledger already has a durable claim. Any error from here leaves it
    // unresolved. Codex needs Enter outside the paste burst.
    sleep(CODEX_PASTE_SETTLE);
    let draft = match begin(false).and_then(|()| observe(&session)) {
        Ok(draft) => draft,
        Err(error) => {
            return Ok(enter_not_sent(format!(
                "{operation} draft could not be verified: {error:#}"
            )))
        }
    };
    let exact_draft = match &draft.composer {
        ReplyBox::Draft(Some(shown)) => matches_single_line_draft(shown, text),
        ReplyBox::WrappedDraft(rows) => matches_wrapped_entry(rows, text).is_some(),
        _ => false,
    };
    if !exact_draft {
        return Ok(enter_not_sent(format!(
            "Codex did not show the complete {operation} draft before Enter"
        )));
    }
    if Some(draft.sequence) != pasted["last_input"].as_u64()
        || draft.dimensions != ready.dimensions
        || reply_input_paused(&ready.visible, &draft.visible)
        || !history(&draft.visible).is_some_and(|rows| {
            rows == baseline || added_history(&baseline, &rows).is_some_and(<[_]>::is_empty)
        })
    {
        return Ok(enter_not_sent(format!(
            "Codex input sequence or viewport history could not be verified before {operation} Enter"
        )));
    }
    let (entered, enter_may_have_written) = session.input(draft.sequence, "\r", &check_write);
    if !enter_may_have_written {
        let diagnostic = match entered {
            Ok(answer) => answer["diagnostic"]
                .as_str()
                .unwrap_or("bundled Enter frame was not sent")
                .to_owned(),
            Err(error) => format!("{operation} Enter could not be authorized: {error:#}"),
        };
        return Ok(enter_not_sent(diagnostic));
    }
    let entered = entered?;
    if entered["result"] == "refused" {
        return Ok(enter_not_sent(
            "bundled runtime refused Enter before writing to the PTY",
        ));
    }
    ensure!(
        entered["result"] == "accepted",
        "bundled Enter was not confirmed"
    );
    for _ in 0..2 {
        sleep(Duration::from_millis(300));
        let after = observe(&session)?;
        ensure!(
            Some(after.sequence) == entered["last_input"].as_u64()
                && after.dimensions == ready.dimensions
                && !reply_input_paused(&before.visible, &after.visible)
                && matches!(after.composer, ReplyBox::Empty),
            "Codex did not confirm submission in the bundled viewport"
        );
        ensure!(
            history(&after.visible)
                .is_some_and(|after| appended_user_entry(&baseline, &after, text).is_some()),
            "Codex did not show a new {operation} entry in the bundled viewport"
        );
    }
    Ok(json!({"result":"accepted","inputEvidence":APPENDED_USER_ENTRY}))
}

#[cfg(test)]
mod tests {
    use super::{appended_user_entry, complete_user_entry};

    #[test]
    fn accepts_a_new_wrapped_entry_after_the_viewport_scrolls() {
        let before = [
            "› Prior task",
            "",
            "• History item 1",
            "• History item 2",
            "",
        ];
        let after = [
            "• History item 1",
            "• History item 2",
            "",
            "› 提醒 café",
            "  回来",
            "",
        ];
        assert!(appended_user_entry(&before, &after, "提醒 café 回来").is_some());
    }

    #[test]
    fn rejects_an_old_entry_and_boundaries_without_distinct_history() {
        let entry = "› Same text";
        let before = ["• Prior history", entry, "", "• Last prior line", ""];
        assert!(appended_user_entry(&before, &before, "Same text").is_none());
        assert!(appended_user_entry(&[], &[entry, ""], "Same text").is_none());
        assert!(appended_user_entry(&before, &[entry, ""], "Same text").is_none());
        assert!(
            appended_user_entry(&before, &["• Last prior line", "", entry, ""], "Same text")
                .is_none()
        );
        let repeated = ["• Old", "• Repeated", "• Repeated", ""];
        let after = ["• Repeated", "• Repeated", "", entry, ""];
        assert!(appended_user_entry(&repeated, &after, "Same text").is_none());
        let anchor = ["• First anchor", "• Second anchor", ""];
        let before = [&[entry, ""][..], &anchor].concat();
        let after = [&anchor[..], &[entry, ""]].concat();
        assert!(appended_user_entry(&before, &after, "Same text").is_none());
        let after = [&before[..], &[entry, ""]].concat();
        assert!(appended_user_entry(&before, &after, "Same text").is_some());
    }

    #[test]
    fn bundled_continue_requires_the_complete_wrapped_brief() {
        let original = ["› Prior completed task", ""];
        let text = "[router] Next task --attempt a-123 --callback-ref abcd";
        let draft = [
            "› [router] Next task",
            "  --attempt a-123 --callback-ref ab",
            "  cd",
            "",
        ];
        assert!(complete_user_entry(&draft, text).is_some());
        assert!(complete_user_entry(&draft[..3], text).is_none());
        assert!(complete_user_entry(
            &draft,
            "[router] Next task --attempt a-123 --callback-ref abce"
        )
        .is_none());
        let with_entry = [original.as_slice(), draft.as_slice()].concat();
        assert!(appended_user_entry(&original, &with_entry, text).is_some());
        assert!(appended_user_entry(&original, &draft, text).is_none());
    }

    #[test]
    fn bundled_reminder_requires_a_complete_new_user_entry() {
        let text = "[router] Message from the controller: ordinary reminder";
        let line = "› [router] Message from the controller: ordinary reminder";
        let previous = ["› Initial task", ""];
        assert!(appended_user_entry(&previous, &[previous[0], "", line, ""], text).is_some());
        assert!(appended_user_entry(
            &previous,
            &[previous[0], "", line, "  wrapped continuation", ""],
            text
        )
        .is_none());
        assert!(
            appended_user_entry(&previous, &[previous[0], "", line, "", line, ""], text).is_none()
        );
        assert!(appended_user_entry(&previous, &[line, ""], text).is_none());
        assert!(appended_user_entry(&previous, &[previous[0], "", line, "", line], text).is_none());
    }
}
