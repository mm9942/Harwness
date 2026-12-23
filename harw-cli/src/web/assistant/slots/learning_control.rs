//! What the assistant has learned, with the reviewed ways to correct, forget,
//! pin or pause it. Nothing is kept here: every answer carries what the next
//! step repeats. Every change needs a preview of the host. A change that only
//! takes something away from learning needs no code, every other one needs a
//! fresh code from the enrolled device. A change without an answer stays
//! uncertain. Only the owner can send exactly the same change again. Sharing a
//! lesson needs a code and its review names the exact text and every reader. A
//! note field can take over notes automatically, within the bounds of the host.
//! Every other permission for automatic learning is given only on the server.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantLearnedField as Field, AssistantLearnedPreference as Preference,
    AssistantLearningActivityRow as ActivityRow, AssistantLearningControlAction as Call,
    AssistantLearningControlChange as Change, AssistantLearningControlReply as Reply,
    AssistantLearningControlRequest as Request, AssistantLearningControlResult as Outcome,
    AssistantLearningDestination as Destination, AssistantLearningEvidence as Evidence,
    AssistantLearningMode as Mode, AssistantLearningNote as Note,
    AssistantLearningNoteChange as NoteChange, AssistantLearningNoteEffect as Effect,
    AssistantLearningNoteFieldRow as NoteFieldRow, AssistantLearningNoteMode as NoteMode,
    AssistantLearningPolicy as Policy, AssistantLearningReader as Reader,
    AssistantLearningRefusal as Refusal, AssistantLearningSharedCopy as SharedCopy,
    AssistantLearningSlotRow as SlotRow, AssistantThreadId, SdkError,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing, token,
};
use super::{Handled, Slot, work_control};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device,
    run,
};

const LEASE: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Show {},
    Activity {
        from: Option<Next>,
    },
    Notes {
        from: Option<Next>,
    },
    /// The spaces for a lesson and the own copies. A later page starts at this
    /// copy.
    Sharing {
        from: Option<u16>,
    },
    Preview {
        expected: String,
        change: Change,
    },
    Apply {
        confirm: Confirm,
    },
    /// Offers the same review to the enrolled device again. A used code has
    /// withdrawn it there. Nothing is sent to the host.
    Renew {
        confirm: Confirm,
    },
}

/// A later page of the activity or the notes belongs to the state of the first
/// one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Next {
    offset: u16,
    expected: String,
}

/// Everything that the confirmation repeats. The browser returns it unchanged,
/// so another attempt sends the same content under the same request ID.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    expected: String,
    change: Change,
    review: String,
    review_until: String,
    request_id: String,
    handle: String,
}

impl Confirm {
    fn until(&self) -> Result<Timestamp> {
        self.review_until
            .parse::<Timestamp>()
            .ok()
            .filter(|until| until.to_string() == self.review_until)
            .ok_or(Failure::Invalid)
    }

    fn call(&self) -> Result<Call> {
        Ok(Call::Apply {
            expected: number(&self.expected)?,
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.until()?,
            request_id: self.request_id.clone(),
        })
    }
}

/// JavaScript loses digits of a large integer, so a generation is always the
/// exact decimal text the page sent before.
fn number(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| *number < u64::MAX && number.to_string() == text)
        .ok_or(Failure::Invalid)
}

/// What a browser may ask for at all. A new permission for learned values,
/// their automatic learning and a model are given only on the server. The host
/// bounds the automatic mode of a note field. Only the conversation on display
/// can be switched here, and never that of a project.
fn supported(change: &Change, shown: Option<&AssistantThreadId>) -> bool {
    match change {
        Change::Configure {
            mode,
            allow_model,
            allow_remote_review,
            ..
        } => *mode == Mode::Propose && !allow_model && *allow_remote_review,
        Change::Conversation { thread, .. } => {
            thread.as_ref() == shown && !work_control::in_project(shown)
        }
        Change::SetManual { .. }
        | Change::Pause {}
        | Change::Resume {}
        | Change::Pin { .. }
        | Change::Unpin { .. }
        | Change::Correct { .. }
        | Change::Forget { .. }
        | Change::Share { .. }
        | Change::Unshare { .. }
        | Change::Note { .. } => true,
    }
}

/// The host admits this path through the conversation rights. Whether the
/// device may also write is reported only in the answer.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [
            Capability::Discover,
            Capability::ReadConversation,
            Capability::SendMessage,
        ]
        .iter()
        .all(|right| grant.capabilities.contains(right))
    })
}

/// Only a change that can add or replace something needs the enrolled device.
fn needs_device(operation: &Value) -> bool {
    matches!(
        Operation::deserialize(operation),
        Ok(Operation::Apply { confirm }) if !confirm.change.narrows()
    )
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(async move {
        let thread = work_control::conversation(session)?;
        let mut answer = visit(session, home, access, operation, thread.as_ref()).await?;
        // The page never shows an answer in another conversation.
        answer["thread"] = json!(thread);
        Ok(answer)
    })
}

async fn visit(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
    thread: Option<&AssistantThreadId>,
) -> Result<Value> {
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    let (call, confirm) = match operation {
        // The browser never names the conversation of a read.
        Operation::Show {} => {
            let call = Call::Status {
                thread: thread.cloned(),
            };
            (call, None)
        }
        Operation::Activity { from } => (activity(from)?, None),
        Operation::Notes { from } => (notes(from)?, None),
        Operation::Sharing { from } => {
            let call = Call::Sharing {
                offset: from.unwrap_or(0),
            };
            (call, None)
        }
        Operation::Preview { expected, change } => {
            let call = Call::Preview {
                expected: number(&expected)?,
                change,
            };
            (call, None)
        }
        Operation::Apply { confirm } => (confirm.call()?, Some(confirm)),
        Operation::Renew { confirm } => return renew(session, home, grant, &confirm, thread),
    };
    if let Call::Preview { change, .. } | Call::Apply { change, .. } = &call
        && !supported(change, thread)
    {
        // A confirmation of another conversation was not sent.
        return Err(if confirm.is_some() {
            Failure::Review
        } else {
            Failure::Invalid
        });
    }
    if !valid(session, grant, &call)? {
        return Ok(json!({"status":"invalid"}));
    }
    if let Some(confirm) = &confirm {
        if proof(session, grant, confirm)? != confirm.handle {
            return Err(Failure::Review);
        }
        // An ended review must not use up the code.
        if confirm.until()? <= Timestamp::now() {
            return Ok(json!({"status":"expired"}));
        }
        if !confirm.change.narrows() {
            session
                .binding
                .authorize(
                    home,
                    &confirm.handle,
                    access.code.as_deref().ok_or(Failure::Review)?,
                )
                .map_err(|()| Failure::Review)?;
        }
    }
    let writes = call.writes();
    let continues = matches!(
        call,
        Call::Activity {
            expected: Some(_),
            ..
        } | Call::Notes {
            expected: Some(_),
            ..
        } | Call::Preview { .. }
    );
    let missing = unavailable(&call);
    let previewed = match &call {
        Call::Preview { change, .. } => Some(change.clone()),
        _ => None,
    };
    let start = Instant::now();
    let reply = match exchange(session, home, grant, call).await {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // A withdrawn grant still ends the view here. Another failure must
            // not hide that a change may have arrived.
            if matches!(reason, Failure::Denied | Failure::Unsupported)
                && let Err(lost) = session.refresh_permissions().await
                && (!writes || matches!(lost, Failure::Denied))
            {
                return Err(lost);
            }
            return failed(writes, continues, missing, reason)
                .map(|status| json!({"status":status}));
        }
    };
    match &reply.result {
        Outcome::Status { .. } => view(session, &reply, start, false, thread),
        Outcome::Activity { rows, next_offset } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"activity", "valid_ms":left.as_millis(),
                "generation":reply.generation.to_string(),
                "rows":rows.iter().map(check).collect::<Vec<_>>(), "next":next_offset,
            }))
        }
        Outcome::Review {
            review,
            review_until,
            discards,
            preferences_removed,
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let change = previewed.ok_or(Failure::Changed)?;
            let confirm = reviewed(session, grant, &reply, change, review, *review_until)?;
            let narrows = confirm.change.narrows();
            if !narrows {
                offer(session, home, &confirm)?;
            }
            Ok(json!({
                "status":"review", "valid_ms":left.as_millis(), "change":confirm.change,
                "narrows":narrows, "discards":discards, "values_removed":preferences_removed,
                "confirm":confirm,
            }))
        }
        Outcome::ShareReview {
            review,
            review_until,
            ..
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let change = previewed.ok_or(Failure::Changed)?;
            // The facts come first. Without the text no code is offered.
            let mut shown = share_review(&reply.result, &change).ok_or(Failure::Changed)?;
            let confirm = reviewed(session, grant, &reply, change, review, *review_until)?;
            let narrows = confirm.change.narrows();
            if !narrows {
                offer(session, home, &confirm)?;
            }
            shown["valid_ms"] = json!(left.as_millis());
            shown["narrows"] = json!(narrows);
            shown["change"] = json!(confirm.change);
            shown["confirm"] = json!(confirm);
            Ok(shown)
        }
        Outcome::NoteReview {
            review,
            review_until,
            ..
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let change = previewed.ok_or(Failure::Changed)?;
            // The facts come first. Without them no code is offered.
            let mut shown = note_review(&reply.result, &change).ok_or(Failure::Changed)?;
            let confirm = reviewed(session, grant, &reply, change, review, *review_until)?;
            let narrows = confirm.change.narrows();
            if !narrows {
                offer(session, home, &confirm)?;
            }
            shown["valid_ms"] = json!(left.as_millis());
            shown["narrows"] = json!(narrows);
            shown["change"] = json!(confirm.change);
            shown["confirm"] = json!(confirm);
            Ok(shown)
        }
        Outcome::Notes { rows, next_offset } => {
            // The fields say what can be changed. An older host has none, and
            // the notes are still shown.
            let fields = exchange(session, home, grant, Call::NoteFields {})
                .await
                .ok();
            let left = lease(session, &reply, reply.expires_at, start)?;
            let mut shown = note_terms(&reply, fields.as_ref());
            shown["status"] = json!("notes");
            shown["valid_ms"] = json!(left.as_millis());
            shown["writable"] = json!(reply.writable);
            shown["generation"] = json!(reply.generation.to_string());
            // The end of an automatic mode counts from this time.
            shown["checked_at"] = json!(reply.checked_at.to_string());
            shown["rows"] = rows.iter().map(note).collect();
            shown["next"] = json!(next_offset);
            Ok(shown)
        }
        Outcome::Sharing {
            destinations,
            copies,
            next_offset,
        } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"sharing", "valid_ms":left.as_millis(), "writable":reply.writable,
                "generation":reply.generation.to_string(),
                "destinations":destinations.iter().map(destination).collect::<Vec<_>>(),
                "copies":copies.iter().map(copy).collect::<Vec<_>>(), "next":next_offset,
            }))
        }
        // The change is stored, so a late answer is still the truth.
        Outcome::Applied {
            receipt, replayed, ..
        } => Ok(json!({"status":"applied", "receipt":receipt, "replayed":replayed})),
        Outcome::Shared {
            receipt, replayed, ..
        } => {
            let withdrawn = confirm
                .as_ref()
                .is_some_and(|confirm| matches!(confirm.change, Change::Unshare { .. }));
            Ok(json!({
                "status":"shared", "withdrawn":withdrawn, "receipt":receipt, "replayed":replayed,
            }))
        }
        Outcome::Refused { reason } => {
            let sent = confirm.as_ref().map(|confirm| &confirm.change);
            Ok(refused(*reason, previewed.as_ref().or(sent)))
        }
        Outcome::NoteRefused { reason } => Ok(json!({"status":"note_refused", "reason":reason})),
        Outcome::NoteFields { .. } => Err(Failure::Changed),
        Outcome::Unchanged {} => Ok(json!({"status":"unchanged"})),
        Outcome::Protected {} => Ok(json!({"status":"protected"})),
        Outcome::Conflict {} => Ok(reread(session, home, grant, thread).await),
    }
}

/// An older host knows only the switch of the main conversation. For a note
/// the same reasons mean something else, so it has a status of its own.
fn refused(reason: Refusal, change: Option<&Change>) -> Value {
    if matches!(change, Some(Change::Note { .. })) {
        return json!({"status":"note_refused", "reason":reason});
    }
    let named = matches!(
        change,
        Some(Change::Conversation {
            thread: Some(_),
            ..
        })
    );
    if named && reason == Refusal::NotSupported {
        json!({"status":"thread_refused"})
    } else {
        json!({"status":"refused", "reason":reason})
    }
}

fn activity(from: Option<Next>) -> Result<Call> {
    Ok(match from {
        None => Call::Activity {
            offset: 0,
            expected: None,
        },
        Some(next) => Call::Activity {
            offset: next.offset,
            expected: Some(number(&next.expected)?),
        },
    })
}

fn notes(from: Option<Next>) -> Result<Call> {
    Ok(match from {
        None => Call::Notes {
            offset: 0,
            expected: None,
        },
        Some(next) => Call::Notes {
            offset: next.offset,
            expected: Some(number(&next.expected)?),
        },
    })
}

/// The confirmation of one host review. The request ID is made once for this
/// review and never again.
fn reviewed(
    session: &Session,
    grant: NonZeroU64,
    reply: &Reply,
    change: Change,
    review: &str,
    until: Timestamp,
) -> Result<Confirm> {
    let mut confirm = Confirm {
        expected: reply.generation.to_string(),
        change,
        review: review.to_owned(),
        review_until: until.to_string(),
        request_id: token()?,
        handle: String::new(),
    };
    confirm.handle = proof(session, grant, &confirm)?;
    Ok(confirm)
}

/// One exchange. It is never repeated here.
async fn exchange(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    call: Call,
) -> std::result::Result<Reply, SdkError> {
    session
        .client
        .learning_control_if_current(&session.selection, grant, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
}

/// The limits of a request are checked here, so that a wrong entry does not
/// look like a missing function.
fn valid(session: &Session, grant: NonZeroU64, call: &Call) -> Result<bool> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    let request = Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        action: call.clone(),
    };
    Ok(request.validate().is_ok())
}

/// The state is another one now. This only reads it once and sends no change.
async fn reread(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    thread: Option<&AssistantThreadId>,
) -> Value {
    let start = Instant::now();
    let call = Call::Status {
        thread: thread.cloned(),
    };
    exchange(session, home, grant, call)
        .await
        .ok()
        .and_then(|reply| view(session, &reply, start, true, thread).ok())
        .unwrap_or_else(|| json!({"status":"conflict"}))
}

fn view(
    session: &Session,
    reply: &Reply,
    start: Instant,
    conflict: bool,
    thread: Option<&AssistantThreadId>,
) -> Result<Value> {
    let left = lease(session, reply, reply.expires_at, start)?;
    let mut shown = state(reply, thread).ok_or(Failure::Changed)?;
    shown["valid_ms"] = json!(left.as_millis());
    shown["conflict"] = json!(conflict);
    Ok(shown)
}

/// The stored state, with the choice of exactly this conversation. None for
/// another result.
fn state(reply: &Reply, thread: Option<&AssistantThreadId>) -> Option<Value> {
    let Outcome::Status {
        paused,
        fields,
        slots,
        preferences,
        pending,
        conversation,
    } = &reply.result
    else {
        return None;
    };
    let remembered = conversation
        .as_ref()
        .filter(|memory| memory.thread.as_ref() == thread)
        .map(|memory| memory.remember);
    Some(json!({
        "status":"view", "writable":reply.writable,
        "generation":reply.generation.to_string(),
        "persona_revision":reply.persona_revision.to_string(),
        "checked_at":reply.checked_at.to_string(), "paused":paused, "pending":pending,
        // Null means unknown and never becomes a yes.
        "remembered":remembered,
        "fields":fields,
        "slots":slots.iter().map(|row| slot(row, reply.checked_at)).collect::<Vec<_>>(),
        "preferences":preferences.iter().map(preference).collect::<Vec<_>>(),
    }))
}

fn slot(row: &SlotRow, checked_at: Timestamp) -> Value {
    json!({
        "slot":row.slot, "mode":row.mode,
        "policy":row.policy.as_ref().map(|policy| permission(policy, checked_at)),
        "last_check":row.last_check.map(|time| time.to_string()), "incomplete":row.incomplete,
    })
}

fn permission(policy: &Policy, checked_at: Timestamp) -> Value {
    let open = policy.expires_at == Timestamp::MAX;
    json!({
        "sources":policy.sources, "interval_seconds":policy.interval_seconds,
        "remaining":policy.remaining,
        "expires_at":(!open).then(|| policy.expires_at.to_string()), "until_revoked":open,
        // A change of another limit repeats exactly this end.
        "expires_raw":policy.expires_at.to_string(),
        "expired":policy.expires_at <= checked_at,
        "allow_model":policy.allow_model, "allow_remote_review":policy.allow_remote_review,
    })
}

fn preference(row: &Preference) -> Value {
    json!({
        "slot":row.slot, "value":row.value, "reference":row.reference,
        "explicit":row.explicit, "evidence":row.evidence.as_ref().map(evidence),
        "sensitivity":row.sensitivity,
        "valid_until":row.valid_until.map(|time| time.to_string()),
    })
}

/// The page uses the message only to find a text that it already shows.
fn evidence(row: &Evidence) -> Value {
    json!({
        "source":row.source, "observed_at":row.observed_at.map(|time| time.to_string()),
        "message":row.message,
    })
}

fn check(row: &ActivityRow) -> Value {
    json!({
        "id":row.id, "slot":row.slot, "state":row.state, "reason":row.reason,
        "evidence":row.evidence.as_ref().map(evidence),
        "checked_at":row.checked_at.map(|time| time.to_string()),
        "before":row.before.to_string(), "after":row.after.to_string(), "receipt":row.receipt,
    })
}

/// Every unknown member is null, so that the page never has to guess.
fn note(row: &Note) -> Value {
    json!({
        "id":row.id, "field":row.field, "text":row.text, "reason":row.reason,
        "sources":row.sources, "assertion":row.assertion, "scope":row.scope,
        "project":row.project, "confidence":row.confidence,
        "observed_at":row.observed_at.map(|time| time.to_string()),
        "valid_until":row.valid_until.map(|time| time.to_string()), "expired":row.expired,
        "sensitivity":row.sensitivity, "for_model":row.for_model, "state":row.state,
        "shareable":row.shareable,
    })
}

fn note_field(row: &NoteFieldRow) -> Value {
    json!({
        "field":row.field, "built_in":row.built_in, "subject":row.subject,
        "max_chars":row.max_chars, "max_entries":row.max_entries, "used":row.used,
        "max_days":row.max_days, "sensitivity":row.sensitivity, "proposals":row.proposals,
        "automatic_allowed":row.automatic_allowed,
        "automatic":row.automatic.as_ref().map(note_mode),
    })
}

fn note_mode(mode: &NoteMode) -> Value {
    json!({
        "remaining":mode.remaining, "expires_at":mode.expires_at.to_string(),
        "for_model":mode.for_model, "sensitivity":mode.sensitivity,
    })
}

/// The fields and the automatic notes that belong to exactly this state of the
/// notes. Null means that both are unknown and never that there are none.
fn note_terms(notes: &Reply, fields: Option<&Reply>) -> Value {
    let known = fields
        .filter(|fields| fields.generation == notes.generation)
        .and_then(|fields| match &fields.result {
            Outcome::NoteFields {
                rows,
                automatic_notes,
            } => Some((rows, automatic_notes)),
            _ => None,
        });
    json!({
        "fields":known.map(|(rows, _)| rows.iter().map(note_field).collect::<Vec<_>>()),
        "automatic_notes":known.map(|(_, notes)| notes),
    })
}

/// What a note change does. None for another result, and without the note or
/// the mode, because nobody confirms what is not shown.
fn note_review(result: &Outcome, change: &Change) -> Option<Value> {
    let Outcome::NoteReview {
        effect,
        note: shown,
        replaces,
        mode,
        ..
    } = result
    else {
        return None;
    };
    let Change::Note { change: asked } = change else {
        return None;
    };
    let complete = match asked {
        NoteChange::Accept { .. } | NoteChange::Reject { .. } | NoteChange::Remove { .. } => {
            shown.is_some()
        }
        NoteChange::Add { replaces: old, .. } => {
            shown.is_some() && old.is_some() == replaces.is_some()
        }
        NoteChange::Automatic { .. } => mode.is_some(),
        NoteChange::StopAutomatic { .. } => true,
    };
    if !complete || change.narrows() != (*effect == Effect::Removed) {
        return None;
    }
    Some(json!({
        "status":"note_review", "effect":effect, "note":shown.as_deref().map(note),
        "replaces":replaces.as_deref().map(note), "mode":mode.as_ref().map(note_mode),
    }))
}

fn destination(row: &Destination) -> Value {
    json!({
        "space":row.space, "until":row.until.map(|time| time.to_string()),
        "readers":row.readers, "reader_count":row.reader_count,
    })
}

fn copy(row: &SharedCopy) -> Value {
    json!({
        "space":row.space, "fact":row.fact, "revision":row.revision,
        "updated":row.updated.to_string(), "text":row.text, "state":row.state,
    })
}

fn reader(row: &Reader) -> Value {
    json!({
        "instance":row.instance, "state":row.state, "provider":row.provider, "model":row.model,
    })
}

/// What leaves and who receives it. None for another result, and for a share
/// without its text, because nobody confirms a text that is not shown.
fn share_review(result: &Outcome, change: &Change) -> Option<Value> {
    let Outcome::ShareReview {
        space,
        text,
        readers,
        until,
        sources,
        replaces,
        duplicate,
        ..
    } = result
    else {
        return None;
    };
    if text.is_none() && !matches!(change, Change::Unshare { .. }) {
        return None;
    }
    Some(json!({
        "status":"share_review", "space":space, "text":text,
        "readers":readers.iter().map(reader).collect::<Vec<_>>(),
        "until":until.map(|time| time.to_string()), "sources":sources,
        "replaces":replaces, "duplicate":duplicate,
    }))
}

/// The time that remains for one answer.
fn lease(session: &Session, reply: &Reply, expires: Timestamp, start: Instant) -> Result<Duration> {
    let until = grant_deadline(start, reply.checked_at, expires)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(left)
}

/// The time that remains for a review which the host made earlier.
fn remaining(until: Timestamp, now: Timestamp) -> Option<Duration> {
    Duration::try_from(until.duration_since(now))
        .ok()
        .filter(|left| !left.is_zero())
        .map(|left| left.min(LEASE))
}

/// Only for a change that needs a code. Any other one is simply sent again.
fn renew(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    confirm: &Confirm,
    thread: Option<&AssistantThreadId>,
) -> Result<Value> {
    if confirm.change.narrows() {
        return Err(Failure::Invalid);
    }
    if !supported(&confirm.change, thread) {
        return Err(Failure::Review);
    }
    if proof(session, grant, confirm)? != confirm.handle {
        return Err(Failure::Review);
    }
    let Some(left) = remaining(confirm.until()?, Timestamp::now()) else {
        return Ok(json!({"status":"expired"}));
    };
    offer(session, home, confirm)?;
    Ok(json!({"status":"renewed", "valid_ms":left.as_millis(), "confirm":confirm}))
}

/// Binds the confirmation to this login, selection, grant, conversation and
/// the exact host preview with its request ID.
fn proof(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<String> {
    let scope = (
        &session.binding,
        &session.selected,
        grant,
        session.chat.thread(),
    );
    seal(&scope, confirm)
}

fn seal(scope: &impl Serialize, confirm: &Confirm) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/learning-control/v1",
        scope,
        &confirm.expected,
        &confirm.change,
        &confirm.review,
        &confirm.review_until,
        &confirm.request_id,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// Show the change on the enrolled device, which gives the code for it.
fn offer(session: &Session, home: &Path, confirm: &Confirm) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: confirm.handle.clone(),
                summary: summary(label.instance.key.instance_id.as_str(), confirm),
            }],
        )
        .map_err(|()| Failure::Review)
}

/// The kind of the change and its field only, never a value, a text or the
/// name of a shared space, a conversation or a field that the owner defined.
fn summary(instance: &str, confirm: &Confirm) -> String {
    let change = match &confirm.change {
        Change::Configure { slot, .. } => {
            format!("Lernen: Freigabe einschränken, {}", field_name(slot.field))
        }
        Change::Resume {} => "Lernen: fortsetzen".into(),
        Change::Unpin { field } => format!("Lernen: Schutz für {} aufheben", field_name(*field)),
        Change::Correct { slot, .. } => {
            format!("Lernen: Wert korrigieren, {}", field_name(slot.field))
        }
        Change::Conversation {
            thread: Some(_),
            remember: true,
        } => "Benanntes Gespräch wieder für Lernen und Gedächtnis zulassen".into(),
        Change::Conversation {
            thread: None,
            remember: true,
        } => "Gespräch wieder für Lernen und Gedächtnis zulassen".into(),
        Change::Share { .. } => "Lernen: Lehre teilen".into(),
        Change::Note { change } => note_summary(change),
        // These need no code and are never offered to the device.
        Change::SetManual { .. }
        | Change::Pause {}
        | Change::Pin { .. }
        | Change::Forget { .. }
        | Change::Unshare { .. }
        | Change::Conversation {
            remember: false, ..
        } => "Lernen: weniger zulassen".into(),
    };
    format!("UIA {instance} · {change} · Prüfsumme {}", confirm.handle)
}

fn note_summary(change: &NoteChange) -> String {
    let (mut text, for_model) = match change {
        NoteChange::Accept { for_model, .. } => (
            "Lernen: Notiz annehmen oder ihre Freigabe ändern".to_owned(),
            *for_model == Some(true),
        ),
        NoteChange::Add {
            replaces,
            for_model,
            ..
        } => {
            let text = if replaces.is_some() {
                "Lernen: Notiz ersetzen"
            } else {
                "Lernen: Notiz hinzufügen"
            };
            (text.to_owned(), *for_model)
        }
        NoteChange::Automatic {
            field, for_model, ..
        } => (
            format!(
                "Lernen: Notizen automatisch übernehmen, {}",
                note_field_name(field)
            ),
            *for_model,
        ),
        // These need no code and are never offered to the device.
        NoteChange::Reject { .. }
        | NoteChange::Remove { .. }
        | NoteChange::StopAutomatic { .. } => ("Lernen: weniger zulassen".to_owned(), false),
    };
    if for_model {
        text.push_str(", für das Modell gedacht");
    }
    text
}

/// A name that the owner gave stays private.
fn note_field_name(field: &str) -> &'static str {
    match field {
        "personality_profile" => "Persönlichkeit",
        "identity_narrative" => "Identität",
        "user_understanding" => "Bild von dir",
        "strengths" => "Stärken",
        "limitations" => "Grenzen",
        "lessons_learned" => "Lehre aus der Arbeit",
        "development_goals" => "Entwicklungsziele",
        "open_questions" => "Offene Fragen",
        "current_focus" => "Aktueller Schwerpunkt",
        "shared_history" => "Gemeinsame Geschichte",
        "cooperation_preferences" => "Zusammenarbeit",
        _ => "eigenes Feld",
    }
}

fn field_name(field: Field) -> &'static str {
    match field {
        Field::CommunicationStyle => "Kommunikationsstil",
        Field::Interests => "Interessen",
        Field::SelfDescription => "Selbstbeschreibung",
        Field::WorkingStyle => "Arbeitsstil",
    }
}

/// An older host refuses these two like a wrong request. The page must neither
/// show that as an empty list nor claim a cause.
fn unavailable(call: &Call) -> &'static str {
    match call {
        Call::Notes { .. } | Call::NoteFields {} => "notes_unavailable",
        Call::Sharing { .. } => "sharing_unavailable",
        Call::Status { .. } | Call::Activity { .. } | Call::Preview { .. } | Call::Apply { .. } => {
            "unavailable"
        }
    }
}

/// A missing function must neither end the login nor close the conversation,
/// and a change without an answer may have taken effect. The host refuses a
/// further step when its state has changed.
fn failed(
    writes: bool,
    continues: bool,
    missing: &'static str,
    reason: Failure,
) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if continues => Ok("conflict"),
        Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok(missing),
        _ => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const UNTIL: &str = "2026-05-01T10:00:00.123456789Z";

    fn parse(value: Value) -> Result<Operation> {
        serde_json::from_value(value).map_err(|_| Failure::Invalid)
    }

    fn style() -> Value {
        json!({"field":"communication_style","scope":"instance"})
    }

    fn configure() -> Value {
        json!({
            "kind":"configure", "slot":style(), "mode":"propose", "sources":["owner_messages"],
            "interval_seconds":3600, "budget":4, "expires_at":UNTIL, "allow_model":false,
            "allow_remote_review":true,
        })
    }

    fn correct() -> Value {
        json!({
            "kind":"correct", "slot":style(), "value":"formal", "replaces":"ef".repeat(32),
        })
    }

    fn share() -> Value {
        json!({"kind":"share", "note":"a1".repeat(32), "space":"team", "text":"Check it first"})
    }

    fn unshare() -> Value {
        json!({"kind":"unshare", "space":"team", "fact":"lesson-1", "revision":2})
    }

    fn note_change(change: Value) -> Value {
        json!({"kind":"note", "change":change})
    }

    fn accept() -> Value {
        note_change(json!({"kind":"accept", "note":"a1".repeat(32), "for_model":true}))
    }

    fn add() -> Value {
        note_change(json!({
            "kind":"add", "field":"lessons_learned", "text":"Check it first",
            "reason":"Two plans had gaps", "for_model":false, "replaces":"a1".repeat(32),
        }))
    }

    fn automatic(field: &str) -> Value {
        note_change(json!({
            "kind":"automatic", "field":field, "budget":8, "expires_at":UNTIL, "for_model":true,
        }))
    }

    fn stop() -> Value {
        note_change(json!({"kind":"stop_automatic", "field":"lessons_learned"}))
    }

    fn lesson() -> Value {
        json!({
            "id":"a1".repeat(32), "field":"lessons_learned", "text":"Check it first",
            "reason":"Two plans had gaps", "sources":["owner_entry"], "assertion":"stated",
            "scope":"instance", "expired":false, "sensitivity":"normal", "for_model":false,
            "state":"active", "shareable":true,
        })
    }

    /// Every kind of change, and whether it needs a code.
    fn changes() -> Vec<(Value, bool)> {
        vec![
            (json!({"kind":"pause"}), false),
            (json!({"kind":"pin","field":"interests"}), false),
            (json!({"kind":"set_manual","slot":style()}), false),
            (json!({"kind":"forget","slot":style()}), false),
            (json!({"kind":"conversation","remember":false}), false),
            (unshare(), false),
            (
                note_change(json!({"kind":"reject", "note":"a1".repeat(32)})),
                false,
            ),
            (
                note_change(json!({"kind":"remove", "note":"a1".repeat(32)})),
                false,
            ),
            (stop(), false),
            (accept(), true),
            (add(), true),
            (automatic("lessons_learned"), true),
            (json!({"kind":"resume"}), true),
            (json!({"kind":"unpin","field":"interests"}), true),
            (correct(), true),
            (configure(), true),
            (share(), true),
            (json!({"kind":"conversation","remember":true}), true),
        ]
    }

    fn confirm(change: Value) -> Value {
        json!({
            "expected":"4", "change":change, "review":"ab".repeat(32), "review_until":UNTIL,
            "request_id":"request-1", "handle":"cd".repeat(32),
        })
    }

    fn reply(result: Value) -> serde_json::Result<Reply> {
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"assistant-1"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"personal","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "generation":u64::MAX - 1,
            "persona_revision":7, "checked_at":"2026-01-02T10:00:00Z",
            "expires_at":"2026-01-02T10:01:30Z", "writable":true, "result":result,
        }))
    }

    #[test]
    fn only_known_operations_and_members_are_accepted() {
        let mut known = vec![
            json!({"op":"show"}),
            json!({"op":"activity"}),
            json!({"op":"activity","from":null}),
            json!({"op":"activity","from":{"offset":32,"expected":"7"}}),
            json!({"op":"notes"}),
            json!({"op":"notes","from":{"offset":16,"expected":"7"}}),
            json!({"op":"sharing"}),
            json!({"op":"sharing","from":16}),
        ];
        for (change, _) in changes() {
            known.push(json!({"op":"preview","expected":"0","change":change}));
            known.push(json!({"op":"apply","confirm":confirm(change.clone())}));
            known.push(json!({"op":"renew","confirm":confirm(change)}));
        }
        for known in known {
            assert!(parse(known.clone()).is_ok(), "{known}");
        }
        let mut wider = confirm(correct());
        wider["code"] = json!("ab");
        for unknown in [
            json!({"op":"show","thread":"other"}),
            json!({"op":"configure"}),
            json!({"op":"activity","from":{"offset":32}}),
            json!({"op":"activity","from":{"offset":32,"expected":7}}),
            json!({"op":"notes","from":{"offset":16}}),
            json!({"op":"sharing","from":-1}),
            json!({"op":"sharing","from":{"offset":16,"expected":"7"}}),
            json!({"op":"preview","expected":3,"change":{"kind":"pause"}}),
            json!({"op":"preview","expected":"3","change":{"kind":"pause","slot":style()}}),
            json!({"op":"preview","expected":"3","change":{"kind":"reset"}}),
            json!({"op":"apply","confirm":wider}),
            json!({"op":"apply"}),
            Value::Null,
        ] {
            assert!(parse(unknown.clone()).is_err(), "{unknown}");
        }
    }

    #[test]
    fn only_a_change_that_adds_or_replaces_needs_a_code() {
        for (change, needed) in changes() {
            let apply = json!({"op":"apply","confirm":confirm(change.clone())});
            assert_eq!((SLOT.needs_device)(&apply), needed, "{change}");
            for other in [
                json!({"op":"preview","expected":"4","change":change.clone()}),
                json!({"op":"renew","confirm":confirm(change.clone())}),
                // An unreadable confirmation is refused later.
                json!({"op":"apply","confirm":{"change":change}}),
            ] {
                assert!(!(SLOT.needs_device)(&other), "{other}");
            }
        }
        for other in [
            json!({"op":"show"}),
            json!({"op":"activity"}),
            json!({"op":"notes"}),
            json!({"op":"sharing"}),
            Value::Null,
        ] {
            assert!(!(SLOT.needs_device)(&other));
        }
    }

    #[test]
    fn a_browser_asks_for_no_new_permission_and_no_other_conversation() -> TestResult {
        for (change, _) in changes() {
            assert!(supported(&serde_json::from_value(change)?, None));
        }
        for (member, wider) in [
            ("mode", json!("automatic")),
            ("mode", json!("manual")),
            ("allow_model", json!(true)),
            ("allow_remote_review", json!(false)),
        ] {
            let mut change = configure();
            change[member] = wider;
            assert!(
                !supported(&serde_json::from_value(change)?, None),
                "{member}"
            );
        }
        // Only the switch of the conversation on display is accepted.
        let project = format!("project-{}", "ab".repeat(32));
        let switch = |thread: Option<&str>| {
            serde_json::from_value::<Change>(match thread {
                Some(thread) => json!({"kind":"conversation","thread":thread,"remember":false}),
                None => json!({"kind":"conversation","remember":false}),
            })
        };
        for (named, shown, accepted) in [
            (None, None, true),
            (Some("house"), Some("house"), true),
            (Some("house"), None, false),
            (None, Some("house"), false),
            (Some("other"), Some("house"), false),
            (Some(project.as_str()), Some(project.as_str()), false),
            (None, Some(project.as_str()), false),
        ] {
            let shown = shown.map(AssistantThreadId::parse).transpose()?;
            assert_eq!(supported(&switch(named)?, shown.as_ref()), accepted);
        }
        // Every other change belongs to the assistant. The bounded automatic
        // mode of a note field is no permission for learned values.
        let shown = AssistantThreadId::parse(&project)?;
        assert!(supported(&Change::Pause {}, Some(&shown)));
        Ok(())
    }

    #[test]
    fn an_older_host_refuses_a_named_conversation_with_its_own_status() -> TestResult {
        let named: Change = serde_json::from_value(
            json!({"kind":"conversation","thread":"house","remember":false}),
        )?;
        let main: Change = serde_json::from_value(json!({"kind":"conversation","remember":false}))?;
        assert_eq!(
            refused(Refusal::NotSupported, Some(&named)),
            json!({"status":"thread_refused"})
        );
        for change in [Some(&main), None] {
            assert_eq!(
                refused(Refusal::NotSupported, change),
                json!({"status":"refused", "reason":"not_supported"})
            );
        }
        assert_eq!(
            refused(Refusal::Paused, Some(&named)),
            json!({"status":"refused", "reason":"paused"})
        );
        Ok(())
    }

    #[test]
    fn a_choice_of_another_conversation_is_unknown() -> TestResult {
        let shown = |memory: Value, thread: Option<&AssistantThreadId>| {
            let reply = reply(json!({
                "kind":"status", "paused":false, "pending":0, "fields":[], "slots":[],
                "preferences":[], "conversation":memory,
            }));
            reply
                .ok()
                .and_then(|reply| state(&reply, thread))
                .map(|state| state["remembered"].clone())
        };
        let house = AssistantThreadId::parse("house")?;
        let named = json!({"thread":"house","remember":true});
        let main = json!({"remember":true});
        assert_eq!(shown(named.clone(), Some(&house)), Some(json!(true)));
        assert_eq!(shown(main.clone(), None), Some(json!(true)));
        assert_eq!(shown(named, None), Some(Value::Null));
        assert_eq!(shown(main, Some(&house)), Some(Value::Null));
        Ok(())
    }

    #[test]
    fn a_generation_is_exact_decimal_text() {
        assert!(matches!(number("0"), Ok(0)));
        let largest = u64::MAX - 1;
        assert!(matches!(number(&largest.to_string()), Ok(value) if value == largest));
        for wrong in ["", "00", "+1", " 1", "1.0", "-1", &u64::MAX.to_string()] {
            assert!(matches!(number(wrong), Err(Failure::Invalid)), "{wrong}");
        }
        assert!(matches!(
            activity(Some(Next {
                offset: 32,
                expected: "7".into()
            })),
            Ok(Call::Activity {
                offset: 32,
                expected: Some(7)
            })
        ));
        assert!(
            activity(Some(Next {
                offset: 32,
                expected: "07".into()
            }))
            .is_err()
        );
    }

    #[test]
    fn the_proof_covers_every_member_of_the_confirmation() -> TestResult {
        let sealed = |value: Value, scope: &str| -> std::result::Result<String, String> {
            let confirm: Confirm =
                serde_json::from_value(value).map_err(|error| error.to_string())?;
            seal(&scope, &confirm).map_err(|_| "seal".to_owned())
        };
        let original = sealed(confirm(correct()), "login")?;
        assert_eq!(original, sealed(confirm(correct()), "login")?);
        assert_ne!(original, sealed(confirm(correct()), "other")?);
        for (member, other) in [
            ("expected", json!("5")),
            ("change", configure()),
            ("review", json!("ef".repeat(32))),
            ("review_until", json!("2026-05-01T10:00:01Z")),
            ("request_id", json!("request-2")),
        ] {
            let mut changed = confirm(correct());
            changed[member] = other;
            assert_ne!(original, sealed(changed, "login")?, "{member}");
        }
        // The handle is the proof itself.
        let mut handled = confirm(correct());
        handled["handle"] = json!("");
        assert_eq!(original, sealed(handled, "login")?);
        Ok(())
    }

    #[test]
    fn another_attempt_sends_the_same_request_until_the_review_ends() -> TestResult {
        let first: Confirm = serde_json::from_value(confirm(configure()))?;
        // The page returns what it received.
        let second: Confirm = serde_json::from_value(serde_json::to_value(&first)?)?;
        let calls = [first.call(), second.call()]
            .map(|call| call.map(|call| serde_json::to_value(&call).ok()));
        let [Ok(Some(one)), Ok(Some(two))] = calls else {
            return Err("call".into());
        };
        assert_eq!(one, two);
        assert_eq!(one["request_id"], json!("request-1"));
        let until: Timestamp = UNTIL.parse()?;
        let second = |offset| until.checked_add(jiff::SignedDuration::from_secs(offset));
        assert_eq!(
            remaining(until, second(-30)?),
            Some(Duration::from_secs(30))
        );
        assert_eq!(remaining(until, until), None);
        assert_eq!(remaining(until, second(1)?), None);
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            let mut changed = confirm(configure());
            changed["review_until"] = json!(wrong);
            let changed: Confirm = serde_json::from_value(changed)?;
            assert!(matches!(changed.call(), Err(Failure::Invalid)));
        }
        Ok(())
    }

    #[test]
    fn an_end_by_revocation_returns_to_the_host_unchanged() -> TestResult {
        let policy: Policy = serde_json::from_value(json!({
            "sources":["owner_messages"], "interval_seconds":60, "remaining":8,
            "expires_at":Timestamp::MAX, "allow_model":false, "allow_remote_review":true,
        }))?;
        let shown = permission(&policy, UNTIL.parse()?);
        assert_eq!(shown.get("expires_at"), Some(&Value::Null));
        assert_eq!(shown["until_revoked"], json!(true));
        assert_eq!(shown["expired"], json!(false));
        let mut change = configure();
        change["expires_at"] = shown["expires_raw"].clone();
        assert!(matches!(
            serde_json::from_value::<Change>(change)?,
            Change::Configure { expires_at, .. } if expires_at == Timestamp::MAX
        ));
        // An ended permission is visible as such.
        assert_eq!(permission(&policy, Timestamp::MAX)["expired"], json!(true));
        Ok(())
    }

    #[test]
    fn the_device_sees_the_field_and_never_a_value() -> TestResult {
        for (change, needed) in changes() {
            let confirm: Confirm = serde_json::from_value(confirm(change))?;
            let text = summary("mira-1", &confirm);
            assert!(text.contains("mira-1") && text.ends_with(&confirm.handle));
            assert!(!text.contains("formal") && !text.contains("förmlich"));
            // Neither the shared text nor the space or the copy.
            assert!(!text.contains("Check") && !text.contains("team") && !text.contains("lesson"));
            assert_eq!(needed, !text.contains("weniger zulassen"), "{text}");
        }
        let named = json!({"kind":"conversation","thread":"house-7","remember":true});
        let confirm: Confirm = serde_json::from_value(confirm(named))?;
        let text = summary("mira-1", &confirm);
        assert!(text.contains("Benanntes Gespräch") && !text.contains("house-7"));
        Ok(())
    }

    #[test]
    fn a_lost_change_is_uncertain_and_a_missing_function_only_a_status() {
        for reason in [
            Failure::Offline,
            Failure::Denied,
            Failure::Unsupported,
            Failure::Invalid,
            Failure::Busy,
        ] {
            assert!(matches!(
                failed(true, false, "unavailable", reason),
                Ok("uncertain")
            ));
        }
        assert!(matches!(
            failed(false, true, "unavailable", Failure::Denied),
            Ok("conflict")
        ));
        for reason in [Failure::Denied, Failure::Unsupported, Failure::Invalid] {
            assert!(matches!(
                failed(false, false, "unavailable", reason),
                Ok("unavailable")
            ));
        }
        assert!(matches!(
            failed(false, false, "unavailable", Failure::Offline),
            Err(Failure::Offline)
        ));
    }

    #[test]
    fn an_unreadable_sharing_state_is_not_an_empty_one() {
        let sharing = unavailable(&Call::Sharing { offset: 0 });
        let notes = unavailable(&Call::Notes {
            offset: 0,
            expected: None,
        });
        assert_eq!(sharing, "sharing_unavailable");
        assert_eq!(notes, "notes_unavailable");
        // This is how an older host answers.
        assert!(matches!(
            failed(false, false, sharing, Failure::Invalid),
            Ok("sharing_unavailable")
        ));
        assert_eq!(unavailable(&Call::Status { thread: None }), "unavailable");
    }

    #[test]
    fn a_repeated_share_is_the_identical_request() -> TestResult {
        for change in [
            share(),
            unshare(),
            accept(),
            add(),
            automatic("lessons_learned"),
            stop(),
        ] {
            let first: Confirm = serde_json::from_value(confirm(change.clone()))?;
            let second: Confirm = serde_json::from_value(serde_json::to_value(&first)?)?;
            let calls = [first.call(), second.call()]
                .map(|call| call.map(|call| serde_json::to_value(&call).ok()));
            let [Ok(Some(one)), Ok(Some(two))] = calls else {
                return Err("call".into());
            };
            assert_eq!(one, two);
            assert_eq!(one["change"], change);
        }
        Ok(())
    }

    #[test]
    fn a_share_review_has_the_text_and_every_reader() -> TestResult {
        let review = |text: Value| -> serde_json::Result<Outcome> {
            let mut review = json!({
                "kind":"share_review", "review":"cd".repeat(32), "review_until":UNTIL,
                "space":"team", "sources":["verified_work"], "replaces":false,
                "duplicate":false, "readers":[
                    {"instance":"assistant-2", "state":"active", "provider":"local",
                     "model":"small"},
                    {"instance":"assistant-3", "state":"unavailable"},
                ],
            });
            if !text.is_null() {
                review["text"] = text;
            }
            serde_json::from_value(review)
        };
        let (share, unshare) = (
            serde_json::from_value(share())?,
            serde_json::from_value(unshare())?,
        );
        let shown = share_review(&review(json!("Check it first"))?, &share).ok_or("review")?;
        assert_eq!(shown["text"], json!("Check it first"));
        assert_eq!(shown["space"], json!("team"));
        assert_eq!(
            shown["readers"],
            json!([
                {"instance":"assistant-2", "state":"active", "provider":"local", "model":"small"},
                {"instance":"assistant-3", "state":"unavailable", "provider":null, "model":null},
            ])
        );
        assert_eq!(shown.get("until"), Some(&Value::Null));
        assert!(share_review(&review(Value::Null)?, &share).is_none());
        let back = share_review(&review(Value::Null)?, &unshare).ok_or("withdrawal")?;
        assert_eq!(back.get("text"), Some(&Value::Null));
        Ok(())
    }

    #[test]
    fn unknown_stays_null() -> TestResult {
        let answer = reply(json!({
            "kind":"status", "paused":false, "pending":0, "fields":[],
            "slots":[{"slot":style(), "mode":"manual", "incomplete":false}],
            "preferences":[{
                "slot":style(), "value":"concise", "reference":"ef".repeat(32),
                "explicit":false, "sensitivity":"unspecified",
            }],
        }))?;
        let shown = state(&answer, None).ok_or("state")?;
        assert_eq!(shown.get("remembered"), Some(&Value::Null));
        assert_eq!(shown["generation"], json!((u64::MAX - 1).to_string()));
        for member in ["policy", "last_check"] {
            assert_eq!(shown["slots"][0].get(member), Some(&Value::Null));
        }
        let learned = &shown["preferences"][0];
        assert_eq!(learned["sensitivity"], json!("unspecified"));
        for member in ["evidence", "valid_until"] {
            assert_eq!(learned.get(member), Some(&Value::Null));
        }
        assert!(state(&reply(json!({"kind":"unchanged"}))?, None).is_none());
        let row: ActivityRow = serde_json::from_value(json!({
            "id":"ef".repeat(32), "slot":style(), "state":"running",
            "evidence":{"source":"owner_messages"}, "before":7, "after":7,
        }))?;
        let row = check(&row);
        assert_eq!((&row["before"], &row["after"]), (&json!("7"), &json!("7")));
        for member in ["reason", "checked_at", "receipt"] {
            assert_eq!(row.get(member), Some(&Value::Null), "{member}");
        }
        assert_eq!(row["evidence"].get("observed_at"), Some(&Value::Null));
        let row = note(&serde_json::from_value(lesson())?);
        for member in ["project", "confidence", "observed_at", "valid_until"] {
            assert_eq!(row.get(member), Some(&Value::Null), "{member}");
        }
        let row = copy(&serde_json::from_value(json!({
            "space":"team", "fact":"lesson-1", "revision":2, "updated":UNTIL, "state":"current",
        }))?);
        assert_eq!(row.get("text"), Some(&Value::Null));
        Ok(())
    }

    #[test]
    fn a_field_of_the_owner_is_not_named_on_the_device() -> TestResult {
        let named = |field: &str| -> serde_json::Result<String> {
            let confirm: Confirm = serde_json::from_value(confirm(automatic(field)))?;
            Ok(summary("mira-1", &confirm))
        };
        let own = named("secret_garden")?;
        assert!(
            own.contains("eigenes Feld") && !own.contains("garden"),
            "{own}"
        );
        let known = named("lessons_learned")?;
        assert!(known.contains("Lehre aus der Arbeit, für das Modell gedacht"));
        Ok(())
    }

    #[test]
    fn a_refused_note_has_its_own_status() -> TestResult {
        let note: Change = serde_json::from_value(accept())?;
        assert_eq!(
            refused(Refusal::NotPermitted, Some(&note)),
            json!({"status":"note_refused", "reason":"not_permitted"})
        );
        assert_eq!(
            refused(Refusal::NotPermitted, Some(&Change::Pause {})),
            json!({"status":"refused", "reason":"not_permitted"})
        );
        Ok(())
    }

    #[test]
    fn note_fields_count_only_for_the_state_of_the_notes() -> TestResult {
        let notes = reply(json!({"kind":"notes", "rows":[lesson()]}))?;
        let mut fields = reply(json!({
            "kind":"note_fields", "automatic_notes":["a1".repeat(32)], "rows":[{
                "field":"lessons_learned", "built_in":true, "subject":"assistant",
                "max_chars":120, "max_entries":6, "used":1, "sensitivity":"normal",
                "proposals":true, "automatic_allowed":true,
            }],
        }))?;
        let shown = note_terms(&notes, Some(&fields));
        assert_eq!(shown["automatic_notes"], json!(["a1".repeat(32)]));
        for member in ["max_days", "automatic"] {
            assert_eq!(
                shown["fields"][0].get(member),
                Some(&Value::Null),
                "{member}"
            );
        }
        fields.generation -= 1;
        for unknown in [None, Some(&fields), Some(&notes)] {
            assert_eq!(
                note_terms(&notes, unknown),
                json!({"fields":null, "automatic_notes":null})
            );
        }
        Ok(())
    }

    #[test]
    fn a_note_review_is_complete_or_not_offered() -> TestResult {
        let review = |effect: &str, members: Value| -> serde_json::Result<Outcome> {
            let mut review = json!({
                "kind":"note_review", "review":"cd".repeat(32), "review_until":UNTIL,
                "effect":effect,
            });
            if let (Some(review), Some(members)) = (review.as_object_mut(), members.as_object()) {
                review.extend(members.clone());
            }
            serde_json::from_value(review)
        };
        let mode = json!({"remaining":8, "expires_at":UNTIL, "for_model":true,
                          "sensitivity":"normal"});
        for (change, effect, members) in [
            (accept(), "when_disclosed", json!({"note":lesson()})),
            (
                add(),
                "owner_only",
                json!({"note":lesson(), "replaces":lesson()}),
            ),
            (
                automatic("lessons_learned"),
                "when_disclosed",
                json!({"mode":mode}),
            ),
        ] {
            let change: Change = serde_json::from_value(change)?;
            let shown = note_review(&review(effect, members.clone())?, &change).ok_or("review")?;
            assert_eq!(shown["effect"], json!(effect));
            // The page never has to guess about a missing member.
            for member in ["note", "replaces", "mode"] {
                let given = members.get(member).is_some();
                assert_eq!(
                    shown.get(member).map(Value::is_null),
                    Some(!given),
                    "{member}"
                );
            }
            assert!(note_review(&review(effect, json!({}))?, &change).is_none());
            assert!(note_review(&review("removed", members)?, &change).is_none());
        }
        let stop: Change = serde_json::from_value(stop())?;
        let ended = review("removed", json!({}))?;
        assert!(note_review(&ended, &stop).is_some());
        assert!(note_review(&ended, &Change::Pause {}).is_none());
        Ok(())
    }
}
