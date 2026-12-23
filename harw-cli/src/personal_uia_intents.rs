//! Changes which an ordinary message of the owner names, as proposals. A
//! proposal has no effect. Only the owner's confirmation has one, and then
//! only through the reviewed path of the target feature, once and with the
//! right of the device for that feature.
//!
//! - [`follow_up`] files an open thread that the owner accepted from a dream.
//! - [`rules`] reads fixed phrases of the owner. The tool of the conversation
//!   reads everything else, see `personal_uia_chat_tools::proposals`.
//! - [`storage`] keeps the proposals in one sealed file of the instance. What
//!   the tool notes stays hidden until the reply is stored.
//! - [`promote`] shows them after that, if the message really says so.
//! - [`remote`] lists and decides them, and [`targets`] speaks to the target
//!   features.
//!
//! An open proposal stays until the owner decides, for at most 30 days. Then
//! it disappears without a question or a notice.

mod follow_up;
mod promote;
mod remote;
mod rules;
mod storage;
mod targets;
#[cfg(test)]
mod tests;

use std::{fs::File, path::Path};

use harw_protocol::uia::{
    AssistantInstanceKey, AssistantIntentBody, AssistantIntentQuestion, AssistantIntentTarget,
    AssistantThreadId, personal_author_item_id,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{ContentDigest, ItemId};
use jiff::{Timestamp, tz::TimeZone};
use serde::Serialize;

pub(crate) use follow_up::sink as follow_up_sink;
pub(crate) use promote::{Reply, promote};
pub(crate) use remote::{Served, install, withdraw};
pub(crate) use rules::{Kind, discusses, due, parse, takes_back, zone_name};

pub(crate) use targets::label;

use storage::{Added, Phase, Row, Writer};

fn unavailable() -> HostError {
    HostError::Denied("Die Vorschläge sind nicht verfügbar.".into())
}

/// A change as it was read, before anything is stored.
pub(crate) struct Draft {
    pub(crate) body: AssistantIntentBody,
    /// What only the owner can answer.
    pub(crate) question: Option<AssistantIntentQuestion>,
    pub(crate) candidates: Vec<AssistantIntentTarget>,
}

/// The message of the owner that a tool works for.
pub(crate) struct Origin<'a> {
    pub(crate) directory: &'a File,
    pub(crate) key: &'a AssistantInstanceKey,
    /// None is the main conversation.
    pub(crate) thread: Option<&'a AssistantThreadId>,
    pub(crate) message: &'a ItemId,
    pub(crate) digest: ContentDigest,
}

/// What became of a noted proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Noted {
    /// Stored, but not shown before the reply is stored too.
    Stored,
    /// There are too many open ones, or this one is too large.
    Full,
    /// Certainly nothing was stored.
    Refused,
    Unknown,
}

/// Note a proposal of the running turn. `evidence` are the words of the
/// message that ask for it. `authorized` is checked directly before the write.
pub(crate) fn note(
    origin: &Origin<'_>,
    draft: Draft,
    evidence: &str,
    authorized: impl FnOnce() -> bool,
) -> Noted {
    if !draft.body.valid() || !storage::EVIDENCE_BYTES.contains(&evidence.len()) {
        return Noted::Refused;
    }
    let now = Timestamp::now();
    let prepared = (|| {
        let writer = Writer::begin(origin.directory, origin.key)?;
        let mut journal = writer.read()?;
        journal.tidy(now);
        let row = Row::new(
            origin.key,
            origin.message,
            origin.digest,
            draft,
            Some(evidence.to_owned()),
            now,
        )?
        .within(origin.key, origin.thread, None)?;
        let added = journal.add(row);
        Ok::<_, HostError>((writer, journal, added))
    })();
    match prepared {
        Err(_) => Noted::Refused,
        Ok((_, _, Added::Full)) => Noted::Full,
        Ok((_, _, Added::Known)) => Noted::Stored,
        Ok((writer, journal, Added::New)) => match writer.save(&journal, authorized) {
            Ok(()) => Noted::Stored,
            Err(_) => Noted::Unknown,
        },
    }
}

/// Whether the tool noted something for this message of the conversation.
/// Takes no lock.
pub(crate) fn has_noted(
    directory: &File,
    key: &AssistantInstanceKey,
    thread: Option<&AssistantThreadId>,
    message: &ItemId,
) -> Result<bool, HostError> {
    Ok(storage::read(directory, key)?
        .staged(thread, message)
        .next()
        .is_some())
}

/// The time zone of the owner: the one of the limits, or else the one of the
/// host. Every proposal with a time names it.
pub(crate) fn zone(
    remote: &Path,
    directory: &File,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    now: Timestamp,
) -> TimeZone {
    let named = crate::personal_uia_policy::Budget::of(remote, directory, catalog, record)
        .and_then(|budget| budget.standing(now))
        .ok()
        .flatten()
        .and_then(|standing| TimeZone::get(&standing.zone).ok())
        .filter(|zone| zone.iana_name().is_some());
    named.unwrap_or_else(|| {
        let system = TimeZone::system();
        // A zone without a name could not be shown to the owner.
        if system.iana_name().is_some() {
            system
        } else {
            TimeZone::UTC
        }
    })
}

/// What became of a proposal of the host itself.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Filed {
    /// It waits for the owner, maybe since an earlier call.
    Waiting(String),
    /// The same proposal is there already and waits no longer. It stays as it
    /// is.
    Decided(String),
    /// One of the limits is reached. Nothing changed.
    Full,
}

/// Stores a proposal of the host itself, which belongs to no reply. It is
/// always one of the main conversation. It is shown at once and has no effect.
/// What it lacks must be its question. The same source, body and question
/// always give the same row. `authorized` is checked directly before the write
/// and must ask no store.
pub(crate) fn file(
    directory: &File,
    key: &AssistantInstanceKey,
    source: &ItemId,
    draft: Draft,
    digest: ContentDigest,
    authorized: impl FnOnce() -> bool,
) -> Result<Filed, HostError> {
    if !draft.body.valid() || !(draft.body.complete() || draft.question.is_some()) {
        return Err(unavailable());
    }
    let now = Timestamp::now();
    let writer = Writer::begin(directory, key)?;
    let mut journal = writer.read()?;
    journal.tidy(now);
    let mut row = Row::new(key, source, digest, draft, None, now)?;
    let id = row.id.clone();
    match journal.add(row.clone()) {
        Added::Full => return Ok(Filed::Full),
        Added::Known => {
            let waits = journal.row(&id).is_some_and(|row| row.phase.waits());
            return Ok(if waits {
                Filed::Waiting(id)
            } else {
                Filed::Decided(id)
            });
        }
        Added::New => {}
    }
    row.head = Some(source.clone());
    row.phase = if row.question.is_some() {
        Phase::NeedsAnswer
    } else {
        Phase::Pending
    };
    journal.put(row)?;
    writer.save(&journal, authorized)?;
    Ok(Filed::Waiting(id))
}

/// Stores a complete proposal like [`file`]. `None` means there are too many
/// open ones.
pub(crate) fn propose(
    directory: &File,
    key: &AssistantInstanceKey,
    source: &ItemId,
    body: AssistantIntentBody,
    digest: ContentDigest,
    authorized: impl FnOnce() -> bool,
) -> Result<Option<String>, HostError> {
    let draft = Draft {
        body,
        question: None,
        candidates: Vec::new(),
    };
    Ok(
        match file(directory, key, source, draft, digest, authorized)? {
            Filed::Waiting(id) | Filed::Decided(id) => Some(id),
            Filed::Full => None,
        },
    )
}

/// Names the source of a proposal that belongs to no single message. The same
/// origin always gives the same name.
pub(crate) fn source_of(
    domain: &str,
    key: &AssistantInstanceKey,
    origin: &(impl Serialize + ?Sized),
) -> Result<ItemId, HostError> {
    let bytes = serde_json::to_vec(&(domain, key, origin)).map_err(|_| unavailable())?;
    personal_author_item_id(ContentDigest::of(&bytes)).map_err(|_| unavailable())
}
