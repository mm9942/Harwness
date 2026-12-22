//! After the reply is stored, the proposals of its message become visible. A
//! noted one counts only if the owner's own words contain what the tool named.
//! What the host read itself from a fixed phrase wins over a noted one.

use std::{fs::File, mem::discriminant};

use harw_protocol::uia::{AssistantInstanceKey, AssistantIntentBody as Body};
use harw_session_host::HostError;
use harw_types::{ContentDigest, ItemId};
use jiff::Timestamp;

use super::{
    Draft,
    rules::{GAP, own_words},
    storage::{Added, Journal, MAX_PER_MESSAGE, Phase, Row, Writer},
};

/// One stored pair of the canonical conversation.
pub(crate) struct Reply<'a> {
    pub(crate) message: &'a ItemId,
    pub(crate) reply: &'a ItemId,
    pub(crate) text: &'a str,
}

/// `local` is the change that a fixed phrase of the message names. `enabled`
/// tells whether the owner still allows the tool. Nothing is written if
/// nothing changes.
pub(crate) fn promote(
    directory: &File,
    key: &AssistantInstanceKey,
    reply: &Reply<'_>,
    local: Option<Draft>,
    enabled: bool,
    authorized: impl FnOnce() -> bool,
) -> Result<(), HostError> {
    let now = Timestamp::now();
    let writer = Writer::begin(directory, key)?;
    let old = writer.read()?;
    let mut journal = old.clone();
    journal.tidy(now);
    settle(&mut journal, key, reply, local, enabled, now)?;
    if journal == old {
        return Ok(());
    }
    writer.save(&journal, authorized)
}

pub(super) fn settle(
    journal: &mut Journal,
    key: &AssistantInstanceKey,
    reply: &Reply<'_>,
    local: Option<Draft>,
    enabled: bool,
    now: Timestamp,
) -> Result<(), HostError> {
    let digest = ContentDigest::of(reply.text.as_bytes());
    let own: Vec<_> = own_words(reply.text).split(GAP).map(squeezed).collect();
    let local = local
        .map(|draft| Row::new(key, reply.message, digest, draft, None, now))
        .transpose()?;
    let noted: Vec<Row> = journal
        .staged(reply.message)
        .filter(|row| enabled && row.digest == digest && said(row, &own))
        .filter(|row| local.as_ref().is_none_or(|local| !same_kind(local, row)))
        .cloned()
        .collect();
    // Every noted row of this message ends here, shown or not.
    journal.remove(|row| row.phase == Phase::Staged && row.message == *reply.message);
    for mut row in local.into_iter().chain(noted).take(MAX_PER_MESSAGE) {
        row.evidence = None;
        let complete = row.question.is_none();
        if journal.add(row.clone()) != Added::New {
            continue;
        }
        if complete {
            answered(journal, &row)?;
        }
        row.head = Some(reply.reply.clone());
        row.phase = if complete {
            Phase::Pending
        } else {
            Phase::NeedsAnswer
        };
        journal.put(row)?;
    }
    Ok(())
}

/// A complete proposal answers the older question about the same kind.
fn answered(journal: &mut Journal, new: &Row) -> Result<(), HostError> {
    let old: Vec<Row> = journal
        .rows
        .iter()
        .filter(|row| {
            row.phase == Phase::NeedsAnswer && row.message != new.message && same_kind(row, new)
        })
        .cloned()
        .collect();
    for mut row in old {
        row.phase = Phase::Dismissed;
        row.question = None;
        row.candidates.clear();
        journal.put(row)?;
    }
    Ok(())
}

/// Ending a schedule and ending work are two kinds.
fn same_kind(one: &Row, other: &Row) -> bool {
    discriminant(&one.body) == discriminant(&other.body)
        && one.cancels() == other.cancels()
        && match (&one.body, &other.body) {
            (Body::LearningWish { wish: one }, Body::LearningWish { wish: other }) => {
                discriminant(one) == discriminant(other)
            }
            _ => true,
        }
}

fn said(row: &Row, own: &[String]) -> bool {
    row.evidence.as_deref().is_some_and(|evidence| {
        let evidence = squeezed(evidence);
        !evidence.is_empty() && own.iter().any(|words| words.contains(&evidence))
    })
}

/// Line breaks and repeated spaces do not matter.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
