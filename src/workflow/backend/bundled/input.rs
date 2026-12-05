//! Ordinary Codex input on the current PTY and input sequence.
use super::{close_blocks_callback, registered_ticket};
use crate::{
    bundled::InputSession,
    workflow::{controller::ControllerError, runtime_fault::DraftHistory},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{path::Path, thread::sleep, time::Duration};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use wfc_herdr::{classify_reply_capture, matches_single_line_draft, reply_input_paused, ReplyBox};

const CODEX_PASTE_SETTLE: Duration = Duration::from_millis(500);
const ENTER_ATTEMPTS: u32 = 5;
const REDRAW_SETTLE: Duration = Duration::from_millis(120);
// Codex's inline composer reserves two prompt columns and one right inset.
const CODEX_INPUT_MARGIN: usize = 3;
// Codex 0.172 replaces larger bracketed pastes with a summary in the editor.
const CODEX_VISIBLE_PASTE_CHARS: usize = 1000;
pub(in crate::workflow) const APPENDED_USER_ENTRY: &str = "bundled-appended-user-entry";
pub(in crate::workflow) const ENTER_NOT_SENT: &str = "enter-not-sent";

struct Composer {
    visible: String,
    composer: ReplyBox,
    sequence: u64,
    dimensions: (u64, u64),
    viewport: Value,
    guarded_paste: bool,
}

#[derive(Clone, Copy)]
enum Submission<'a> {
    Reply,
    Nudge { earlier_reminders: usize },
    Continue { prior_reminder: Option<&'a str> },
}

struct Entry<'a> {
    operation: &'static str,
    text: &'a str,
    reply: bool,
    check_recovery: &'a dyn Fn(&str) -> Result<()>,
}

impl Entry<'_> {
    fn confirm(&self, session: &InputSession, before: &Composer, entered: &Value) -> Result<()> {
        let baseline =
            history(&before.visible).context("Codex has no stable visible transcript")?;
        let written_at = entered["data"]["viewportRevision"]["output"]
            .as_u64()
            .context("bundled Enter is missing its verified viewport revision")?;
        for _ in 0..2 {
            sleep(Duration::from_millis(300));
            let after = observe(session)?;
            ensure!(
                Some(after.sequence) == entered["last_input"].as_u64()
                    && after.viewport["output"]
                        .as_u64()
                        .is_some_and(|output| output > written_at)
                    && after.dimensions == before.dimensions
                    && !reply_input_paused(&before.visible, &after.visible)
                    && matches!(after.composer, ReplyBox::Empty),
                "Codex did not confirm submission in the bundled viewport"
            );
            ensure!(
                history(&after.visible).is_some_and(|after| appended_user_entry(
                    &baseline, &after, self.text, self.reply
                )
                .is_some()),
                "Codex did not show a new {} entry in the bundled viewport",
                self.operation
            );
        }
        Ok(())
    }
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
    let viewport = &answer["data"]["viewportRevision"];
    ensure!(
        viewport["output"].as_u64().is_some() && viewport["resize"].as_u64().is_some(),
        "bundled kernel does not support viewport-guarded input"
    );
    Ok(Composer {
        visible,
        composer,
        sequence,
        dimensions,
        viewport: viewport.clone(),
        guarded_paste: answer["data"]["guardedPaste"] == true,
    })
}

fn rows(viewport: &str) -> Vec<&str> {
    viewport
        .lines()
        .map(|line| line.trim_end_matches(' '))
        .collect()
}

fn user_prompt_body(row: &str) -> Option<&str> {
    row.strip_prefix(['›', '»'])?.strip_prefix(' ')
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
    let first = rows
        .iter()
        .position(|row| !row.is_empty())
        .unwrap_or(rows.len());
    rows.drain(..first);
    Some(rows)
}

fn continue_wrapped_body<'a>(remaining: &'a str, row: &str) -> Option<&'a str> {
    let body = row.strip_prefix("  ").filter(|body| !body.is_empty())?;
    remaining
        .strip_prefix(body)
        .or_else(|| remaining.strip_prefix(' ')?.strip_prefix(body))
}

// Soft-wrap matching identifies candidate rows, including possible older
// entries. It cannot attest to whitespace in an editable draft.
fn matches_wrapped_entry<T: AsRef<str>>(rows: &[T], text: &str) -> Option<()> {
    let (first, rest) = rows.split_first()?;
    let first = user_prompt_body(first.as_ref()).filter(|body| !body.is_empty())?;
    let mut remaining = text.strip_prefix(first)?;
    for row in rest {
        remaining = continue_wrapped_body(remaining, row.as_ref())?;
    }
    remaining.is_empty().then_some(())
}

fn complete_user_entry(rows: &[&str], text: &str) -> Option<()> {
    user_prompt_body(rows.first()?)?;
    matches_wrapped_entry(&rows[..rows.iter().position(|row| row.is_empty())?], text)
}

fn has_distinct_history(rows: &[&str]) -> bool {
    rows.iter()
        .find(|row| !row.is_empty())
        .is_some_and(|first| rows.iter().any(|row| !row.is_empty() && row != first))
}

fn added_history<'a>(before: &[&str], after: &'a [&'a str], reply: bool) -> Option<&'a [&'a str]> {
    if before.is_empty() && reply {
        return Some(after);
    }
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
        retained.iter().find(|row| !row.is_empty())?;
        if (!reply && !has_distinct_history(retained))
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

fn clipped_old_entry(before: &[&str], text: &str) -> bool {
    let Some((first, rest)) = before.split_first() else {
        return false;
    };
    let Some(first) = first.strip_prefix("  ").filter(|part| !part.is_empty()) else {
        return false;
    };
    let Some(end) = rest.iter().position(|row| row.is_empty()) else {
        return false;
    };
    text.char_indices()
        .filter_map(|(start, _)| text[start..].strip_prefix(first))
        .any(|remaining| {
            rest[..end]
                .iter()
                .try_fold(remaining, |body, row| continue_wrapped_body(body, row))
                == Some("")
        })
}

fn appended_user_entry(before: &[&str], after: &[&str], text: &str, reply: bool) -> Option<()> {
    let added = added_history(before, after, reply)?;
    let retained = after.len() - added.len();
    let discarded = before.len() - retained;
    if (discarded > 0 && clipped_old_entry(before, text))
        || (0..discarded).any(|start| complete_user_entry(&before[start..], text).is_some())
    {
        return None;
    }
    let first = added.iter().position(|row| !row.is_empty())?;
    // A reply includes the ID of the uniquely claimed question. When little
    // history remains, require its full body and question ID on one row.
    let weak_reply = reply
        && (before.is_empty() || discarded > 0 && !has_distinct_history(&before[discarded..]));
    if weak_reply {
        if !matches!(&added[first..], [row, "", ..] if user_prompt_body(row) == Some(text)) {
            return None;
        }
    } else {
        complete_user_entry(&added[first..], text)?;
    }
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
            || user_prompt_body(rest[0]) == Some(text)
    };
    (!(first + 1..added.len()).any(later_entry)).then_some(())
}

fn enter_not_sent(diagnostic: impl Into<String>) -> Value {
    json!({"result": ENTER_NOT_SENT, "diagnostic": diagnostic.into()})
}

fn halfwidth_marks(grapheme: &str) -> usize {
    grapheme
        .chars()
        .filter(|ch| matches!(ch, '\u{ff9e}' | '\u{ff9f}'))
        .count()
}

fn codex_input_width(text: &str) -> usize {
    // Codex 0.172 measures each grapheme while wrapping the textarea. Its
    // width helper adds a cell for each halfwidth sound mark.
    text.graphemes(true)
        .map(|grapheme| grapheme.width() + halfwidth_marks(grapheme))
        .sum()
}

fn verification_columns(text: &str, operation: &str) -> Result<u64> {
    ensure!(
        text.chars().take(CODEX_VISIBLE_PASTE_CHARS + 1).count() <= CODEX_VISIBLE_PASTE_CHARS,
        "bundled {operation} exceeds the Codex paste preview limit ({CODEX_VISIBLE_PASTE_CHARS} characters)"
    );
    let max_cols = usize::from(crate::kernel::MAX_VIEWPORT_DIMENSION);
    let text_cols = codex_input_width(text);
    ensure!(
        text_cols.saturating_add(CODEX_INPUT_MARGIN) <= max_cols,
        "bundled {operation} exceeds the widest verifiable Codex input line ({max_cols} columns with the prompt and margin)"
    );
    // A styled terminal capture cannot attribute blank cells to the draft or
    // to Codex's wider glyph positions. Keep exact whitespace verification.
    ensure!(
        !text.graphemes(true).any(|grapheme| {
            let marks = halfwidth_marks(grapheme);
            marks != 0 && grapheme.width() + marks != ghostty_vt::display_width(grapheme)
        }),
        "bundled {operation} cannot verify halfwidth voicing marks: Codex and the terminal use different cell widths"
    );
    Ok(text_cols.max(text.len()).saturating_add(8).min(max_cols) as u64)
}

fn same_transcript(old: &str, new: &str, reply: bool) -> bool {
    let Some((old, new)) = history(old).zip(history(new)) else {
        return false;
    };
    // A repaint can restore or drop leading rows. Keep the known conversation
    // tail so a matching draft in a different transcript cannot be sent.
    old == new
        || added_history(&old, &new, reply).is_some_and(<[_]>::is_empty)
        || added_history(&new, &old, reply).is_some_and(<[_]>::is_empty)
}

fn send_enter_once(
    session: &InputSession,
    draft: &Composer,
    check_write: &impl Fn() -> Result<()>,
) -> Result<Value> {
    let (entered, may_have_written) =
        session.input(draft.sequence, "\r", Some(&draft.viewport), check_write);
    let answer = match entered {
        Err(error) if !may_have_written => {
            return Ok(enter_not_sent(format!(
                "could not authorize Enter: {error:#}"
            )))
        }
        answer => answer?,
    };
    if answer["category"] == "viewport_changed" {
        return Ok(answer);
    }
    if !may_have_written || answer["result"] == "refused" {
        return Ok(enter_not_sent(
            answer["diagnostic"]
                .as_str()
                .unwrap_or("bundled Enter was not written"),
        ));
    }
    ensure!(
        answer["result"] == "accepted",
        "bundled Enter was not confirmed"
    );
    Ok(answer)
}

fn retry_guarded_enter(
    mut draft: Composer,
    entry: &Entry<'_>,
    mut refresh: impl FnMut() -> Result<Composer>,
    mut send: impl FnMut(&Composer) -> Result<Value>,
) -> Result<(Value, Composer)> {
    for attempt in 1..=ENTER_ATTEMPTS {
        let answer = send(&draft)?;
        if answer["category"] != "viewport_changed" {
            return Ok((answer, draft));
        }
        ensure!(
            answer["result"] == "refused" && answer["last_input"] == draft.sequence,
            "bundled viewport refusal did not match the input sequence"
        );
        if attempt == ENTER_ATTEMPTS {
            break;
        }
        // Only the authenticated zero-write refusal from InputSession reaches
        // this path. Allow an application redraw to finish before rereading.
        sleep(REDRAW_SETTLE * attempt);
        let fresh = match refresh() {
            Ok(fresh) => fresh,
            Err(error) => {
                return Ok((
                    enter_not_sent(format!("could not recheck Codex draft: {error:#}")),
                    draft,
                ))
            }
        };
        if fresh.sequence != draft.sequence
            || fresh.dimensions != draft.dimensions
            || fresh.viewport["resize"] != draft.viewport["resize"]
            || reply_input_paused(&draft.visible, &fresh.visible)
            || !matches!(&fresh.composer, ReplyBox::Draft(Some(text)) if matches_single_line_draft(text, entry.text))
            || !same_transcript(&draft.visible, &fresh.visible, entry.reply)
        {
            return Ok((
                enter_not_sent(format!(
                    "Codex {} draft or viewport changed before Enter could be retried",
                    entry.operation
                )),
                draft,
            ));
        }
        draft = fresh;
    }
    Ok((
        enter_not_sent("bundled viewport kept changing before Enter could be written"),
        draft,
    ))
}

fn send_enter(
    session: &InputSession,
    draft: Composer,
    entry: &Entry<'_>,
    begin: &mut impl FnMut(bool) -> Result<()>,
    check_write: &impl Fn() -> Result<()>,
) -> Result<(Value, Composer)> {
    retry_guarded_enter(
        draft,
        entry,
        || {
            begin(false)?;
            check_write()?;
            observe(session)
        },
        |draft| {
            send_enter_once(session, draft, &|| {
                (entry.check_recovery)(&draft.visible)?;
                check_write()
            })
        },
    )
}

fn viewport_restoration(
    session: &InputSession,
    (cols, rows): (u64, u64),
    error: &anyhow::Error,
    sent: bool,
) -> Value {
    let mut result = json!({
        "result": if sent { "unconfirmed" } else { "not-restored" },
        "expected": {"cols":cols,"rows":rows},
        "diagnostic":format!("could not restore the viewport: {error:#}")
    });
    if error.is::<ControllerError>() {
        result["authorization"] = json!("lost");
    }
    if let Ok(snapshot) = session.read() {
        let view = &snapshot["data"];
        result["observed"] = json!({"cols":view["cols"],"rows":view["rows"]});
    }
    result
}

fn enter_wrapped(
    session: &InputSession,
    draft: &Composer,
    entry: &Entry<'_>,
    verification_cols: u64,
    original_history: &[&str],
    begin: &mut impl FnMut(bool) -> Result<()>,
    check_write: &impl Fn() -> Result<()>,
) -> Result<(Value, bool)> {
    // The same visual rows can encode a word split or a missing space. Verify
    // the original bytes in one visual row and bind Enter to that exact frame.
    let (cols, rows) = draft.dimensions;
    if verification_cols <= cols {
        return Ok((
            enter_not_sent("Codex wrapped draft requires a wider verification viewport"),
            false,
        ));
    }
    let (wide, resize_sent) = session.resize(verification_cols, rows, check_write);
    if let Err(error) = &wide {
        if !resize_sent
            || session.read().is_ok_and(|answer| {
                let view = &answer["data"];
                view["cols"] == cols
                    && view["rows"] == rows
                    && view["viewportRevision"]["resize"] == draft.viewport["resize"]
            })
        {
            return Ok((enter_not_sent(format!("{error:#}")), false));
        }
    }
    let verify = || -> Result<Composer> {
        wide?;
        // Codex debounces transcript reflow after a width change. Give the
        // wider layout time to settle before selecting the first guarded frame.
        sleep(REDRAW_SETTLE);
        for _ in 0..10 {
            let shown = observe(session)?;
            ensure!(
                shown.sequence == draft.sequence,
                "input sequence changed during draft verification"
            );
            if shown.dimensions == (verification_cols, rows)
                && !reply_input_paused(&draft.visible, &shown.visible)
                && matches!(&shown.composer, ReplyBox::Draft(Some(body)) if matches_single_line_draft(body, entry.text))
            {
                return Ok(shown);
            }
            sleep(Duration::from_millis(50));
        }
        bail!("Codex did not show the exact single-line draft in the verification viewport")
    };
    let mut confirmed = false;
    let entered = match verify().and_then(|shown| {
        begin(false)?;
        Ok(shown)
    }) {
        Ok(shown) => {
            let result = send_enter(session, shown, entry, begin, check_write);
            // Codex can re-emit scrollback when restoring the original width.
            // Confirm at one width when there is enough history and resizing
            // could not have hidden a matching old visible entry.
            confirmed = result.as_ref().is_ok_and(|(answer, shown)| {
                answer["result"] == "accepted"
                    && !clipped_old_entry(original_history, entry.text)
                    && !(0..original_history.len()).any(|start| {
                        complete_user_entry(&original_history[start..], entry.text).is_some()
                    })
                    && history(&shown.visible).is_some_and(|rows| has_distinct_history(&rows))
                    && entry.confirm(session, shown, answer).is_ok()
            });
            result.map(|(answer, _)| answer)
        }
        Err(error) => Ok(enter_not_sent(format!("{error:#}"))),
    };
    let (restored, restore_sent) = session.resize(cols, rows, check_write);
    if let Err(error) = restored {
        let mut answer = entered.unwrap_or_else(
            |error| json!({"result":"uncertain", "diagnostic":format!("{error:#}")}),
        );
        answer["viewportRestore"] =
            viewport_restoration(session, (cols, rows), &error, restore_sent);
        return Ok((answer, confirmed));
    }
    entered.map(|answer| (answer, confirmed))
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
    prior_reminder: Option<&str>,
    prepare: impl FnMut() -> Result<()>,
    check_write: impl Fn() -> Result<()>,
) -> (Result<Value>, bool) {
    submit_worker_input(
        state, row, text, Submission::Continue { prior_reminder }, prepare, check_write,
    )
}

fn submit_worker_input(
    state: &Path,
    row: &Value,
    text: &str,
    submission: Submission<'_>,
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
    submission: Submission<'_>,
    begin: &mut impl FnMut(bool) -> Result<()>,
    check_write: impl Fn() -> Result<()>,
    mark_possible_write: impl FnOnce(),
) -> Result<Value> {
    let operation = match submission {
        Submission::Reply => "reply",
        Submission::Nudge { .. } => "nudge",
        Submission::Continue { .. } => "continue",
    };
    ensure!(
        row["host"] == "codex",
        "bundled {operation} currently requires Codex"
    );
    ensure!(
        !text.is_empty() && !text.chars().any(char::is_control),
        "invalid bundled {operation} text"
    );
    let verification_cols = verification_columns(text, operation)?;
    let create = &row["create"];
    let ticket = registered_ticket(row)?;
    ensure!(
        !close_blocks_callback(state, row)?,
        "bundled {operation} requires the registered current writable execution"
    );
    let recovery = match submission {
        Submission::Continue { prior_reminder: Some(reminder) } => {
            Some(DraftHistory::read(state, row, ticket, reminder)
                .context("could not verify the pending nudge before continue")?)
        }
        _ => None,
    };
    let check_recovery = |visible: &str| {
        if let Some(proof) = &recovery {
            proof.recheck(row)?;
            ensure!(
                history(visible).is_some_and(|rows| proof.matches_viewport(&rows)),
                "the visible Codex history does not match the original rollout"
            );
        }
        Ok(())
    };
    let session = InputSession::open(state, ticket, &create["identity"])?;
    let before = observe(&session)?;
    ensure!(recovery.is_none() || before.guarded_paste,
        "could not verify the pending nudge: the runtime lacks guarded paste");
    ensure!(
        matches!(before.composer, ReplyBox::Empty)
            && !reply_input_paused(&before.visible, &before.visible),
        "Codex does not show a verified empty writable composer"
    );
    let baseline = history(&before.visible).context("Codex has no stable visible transcript")?;
    check_recovery(&before.visible).context("could not verify the pending nudge before continue")?;
    let reply = matches!(submission, Submission::Reply);
    let entry = Entry {
        operation,
        text,
        reply,
        check_recovery: &check_recovery,
    };
    ensure!(
        reply || !baseline.is_empty(),
        "Codex has no stable visible transcript"
    );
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
    let viewport = recovery.as_ref().map(|_| &ready.viewport);
    let (pasted, may_have_written) = session.input(ready.sequence, &paste, viewport, || {
        check_recovery(&ready.visible)?;
        check_write()
    });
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
    // The authenticated guard refused the first paste before writing any
    // bytes. Only the first input frame can establish a no-send recovery.
    if !may_have_written && pasted["category"] == "viewport_changed" {
        return Ok(json!({"result":"definitely-not-sent","diagnostic":pasted["diagnostic"]}));
    }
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
    let candidate_draft = match &draft.composer {
        ReplyBox::Draft(Some(shown)) => matches_single_line_draft(shown, text),
        ReplyBox::WrappedDraft(rows) => matches_wrapped_entry(rows, text).is_some(),
        _ => false,
    };
    if !candidate_draft {
        return Ok(enter_not_sent(format!(
            "Codex did not show the complete {operation} draft before Enter"
        )));
    }
    if Some(draft.sequence) != pasted["last_input"].as_u64()
        || draft.dimensions != ready.dimensions
        || reply_input_paused(&ready.visible, &draft.visible)
        || !history(&draft.visible).is_some_and(|rows| {
            rows == baseline || added_history(&baseline, &rows, reply).is_some_and(<[_]>::is_empty)
        })
    {
        return Ok(enter_not_sent(format!(
            "Codex input sequence or viewport history could not be verified before {operation} Enter"
        )));
    }
    let (entered, confirmed) = if matches!(draft.composer, ReplyBox::WrappedDraft(_)) {
        enter_wrapped(
            &session,
            &draft,
            &entry,
            verification_cols,
            &baseline,
            begin,
            &check_write,
        )?
    } else {
        let (answer, _) = send_enter(&session, draft, &entry, begin, &check_write)?;
        (answer, false)
    };
    if entered["result"] != "accepted" {
        return Ok(entered);
    }
    let mut result = if confirmed {
        json!({"result":"accepted","inputEvidence":APPENDED_USER_ENTRY})
    } else {
        match entry.confirm(&session, &before, &entered) {
            Ok(()) => json!({"result":"accepted","inputEvidence":APPENDED_USER_ENTRY}),
            Err(error) if entered.get("viewportRestore").is_some() => {
                json!({"result":"uncertain","diagnostic":format!("{error:#}")})
            }
            Err(error) => return Err(error),
        }
    };
    if let Some(restore) = entered.get("viewportRestore") {
        result["viewportRestore"] = restore.clone();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{
        complete_user_entry, retry_guarded_enter, Composer, Entry, ReplyBox, ENTER_NOT_SENT,
    };
    use serde_json::json;

    #[test]
    fn preflight_counts_display_cells_and_the_codex_margin() -> anyhow::Result<()> {
        let max = usize::from(crate::kernel::MAX_VIEWPORT_DIMENSION);
        assert_eq!(
            super::verification_columns(&"a".repeat(max - 3), "nudge")?,
            max as u64
        );
        assert!(super::verification_columns(&"a".repeat(max - 2), "nudge").is_err());
        assert_eq!(
            super::verification_columns(&"界".repeat(480), "nudge")?,
            max as u64
        );
        assert!(super::verification_columns(&"界".repeat(500), "nudge").is_err());
        assert!(
            super::verification_columns(&"e\u{301}".repeat(501), "nudge")
                .unwrap_err()
                .to_string()
                .contains("paste preview limit")
        );
        Ok(())
    }

    #[test]
    fn preflight_counts_repeated_halfwidth_voicing_marks() -> anyhow::Result<()> {
        assert_eq!(super::codex_input_width("ｶﾞﾞ"), 3);
        assert_eq!(super::codex_input_width("ﾊﾟﾟ"), 3);
        let prefix = "x".repeat(400);
        let overflowing = format!("{prefix}{}", "ｶﾞﾞ".repeat(200));
        assert_eq!(overflowing.chars().count(), 1000);
        assert!(super::verification_columns(&overflowing, "nudge")
            .unwrap_err()
            .to_string()
            .contains("widest verifiable"));

        let fits = format!("{prefix}{}", "ｶﾞﾞ".repeat(199));
        assert_eq!(super::codex_input_width(&fits), 997);
        for text in [fits, format!("{prefix}{} ｶﾞﾞ", "ｶﾞﾞ".repeat(197))] {
            assert!(super::verification_columns(&text, "nudge")
                .unwrap_err()
                .to_string()
                .contains("halfwidth voicing marks"));
        }
        assert_eq!(
            super::verification_columns(&format!("{prefix} {}", "界".repeat(298)), "nudge")?,
            1000
        );
        Ok(())
    }

    fn drawn(text: &str, output: u64) -> Composer {
        Composer {
            visible: format!("• prior history\n\n› {text}\n\n  model · fixture"),
            composer: ReplyBox::Draft(Some(text.into())),
            sequence: 7,
            dimensions: (64, 22),
            viewport: json!({"output":output,"resize":1}),
            guarded_paste: true,
        }
    }

    #[test]
    fn only_a_verified_zero_write_refusal_can_retry_enter() -> anyhow::Result<()> {
        let entry = Entry {
            operation: "continue",
            text: "alpha beta",
            reply: false,
            check_recovery: &|_| Ok(()),
        };
        for (fresh, success) in [("alpha beta", true), ("alphabeta", false)] {
            let mut revisions = Vec::new();
            let (answer, _) = retry_guarded_enter(
                drawn(entry.text, 11),
                &entry,
                || Ok(drawn(fresh, 12)),
                |draft| {
                    let output = draft.viewport["output"].as_u64().unwrap();
                    revisions.push(output);
                    Ok(if output == 11 {
                        json!({"result":"refused","category":"viewport_changed","last_input":7})
                    } else {
                        json!({"result":"accepted","last_input":8})
                    })
                },
            )?;
            assert_eq!(
                answer["result"],
                if success { "accepted" } else { ENTER_NOT_SENT }
            );
            assert_eq!(revisions, if success { vec![11, 12] } else { vec![11] });
        }
        let (answer, _) = retry_guarded_enter(
            drawn(entry.text, 11),
            &entry,
            || panic!("an uncertain write must not refresh for another Enter"),
            |_| Ok(json!({"result":"uncertain"})),
        )?;
        assert_eq!(answer["result"], "uncertain");
        assert!(retry_guarded_enter(
            drawn(entry.text, 11),
            &entry,
            || panic!("an unproven refusal must not refresh for another Enter"),
            |_| Ok(json!({"result":"refused","category":"viewport_changed","last_input":8})),
        )
        .is_err());
        let mut writes = 0;
        let (answer, _) = retry_guarded_enter(
            drawn(entry.text, 11),
            &entry,
            || {
                let mut changed = drawn(entry.text, 12);
                changed.visible = changed
                    .visible
                    .replace("prior history", "different conversation");
                Ok(changed)
            },
            |_| {
                writes += 1;
                Ok(json!({"result":"refused","category":"viewport_changed","last_input":7}))
            },
        )?;
        assert_eq!(answer["result"], ENTER_NOT_SENT);
        assert_eq!(writes, 1);
        Ok(())
    }

    fn appended_user_entry(before: &[&str], after: &[&str], text: &str) -> Option<()> {
        super::appended_user_entry(before, after, text, false)
    }

    #[test]
    fn clipped_history_cannot_be_used_as_a_new_input_receipt() {
        let before = [
            "  half",
            "  café",
            "",
            "• first anchor",
            "• last anchor",
            "",
        ];
        let after = [
            "• first anchor",
            "• last anchor",
            "",
            "› Old first",
            "  half",
            "  café",
            "",
        ];
        assert!(appended_user_entry(&before, &after, "Old first half café").is_none());
        assert!(appended_user_entry(&before, &after, "Old first halftime café").is_none());
    }

    #[test]
    fn a_question_bound_reply_can_use_a_compact_viewport() {
        let text = "[router] Answer to question 48: café";
        let entry = "› [router] Answer to question 48: café";
        let after = [entry, ""];
        assert!(super::appended_user_entry(&[], &after, text, true).is_some());
        let before = ["• Old", "• anchor", ""];
        let after = ["• anchor", "", entry, ""];
        assert!(super::appended_user_entry(&before, &after, text, true).is_some());
        assert!(super::appended_user_entry(
            &before,
            &after,
            "[router] Answer to question 49: café",
            true
        )
        .is_none());
    }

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
