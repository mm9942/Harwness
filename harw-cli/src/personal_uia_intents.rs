//! Changes which an ordinary message of the owner names, as proposals. A
//! proposal has no effect. Only the owner's confirmation has one, and then
//! only through the reviewed path of the target feature, once and with the
//! right of the device for that feature.
//!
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
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use harw_types::{ContentDigest, ItemId};
use jiff::{Timestamp, tz::TimeZone};

pub(crate) use promote::{Reply, promote};
pub(crate) use remote::{Served, install};
pub(crate) use rules::{Kind, due, parse, zone_name};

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
        )?;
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

/// Whether the tool noted something for this message. Takes no lock.
pub(crate) fn has_noted(
    directory: &File,
    key: &AssistantInstanceKey,
    message: &ItemId,
) -> Result<bool, HostError> {
    Ok(storage::read(directory, key)?
        .staged(message)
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

/// Stores a complete proposal of the host itself, which belongs to no reply.
/// It is shown at once and has no effect. The same source and body always
/// give the same row. `None` means there are too many open ones. `authorized`
/// is checked directly before the write and must ask no store.
pub(crate) fn propose(
    directory: &File,
    key: &AssistantInstanceKey,
    source: &ItemId,
    body: AssistantIntentBody,
    digest: ContentDigest,
    authorized: impl FnOnce() -> bool,
) -> Result<Option<String>, HostError> {
    if !body.valid() || !body.complete() {
        return Err(unavailable());
    }
    let now = Timestamp::now();
    let writer = Writer::begin(directory, key)?;
    let mut journal = writer.read()?;
    journal.tidy(now);
    let draft = Draft {
        body,
        question: None,
        candidates: Vec::new(),
    };
    let mut row = Row::new(key, source, digest, draft, None, now)?;
    let id = row.id.clone();
    match journal.add(row.clone()) {
        Added::Full => return Ok(None),
        Added::Known => return Ok(Some(id)),
        Added::New => {}
    }
    row.head = Some(source.clone());
    row.phase = Phase::Pending;
    journal.put(row)?;
    writer.save(&journal, authorized)?;
    Ok(Some(id))
}
