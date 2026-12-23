//! Explicit, device-granted notebook. Session state contains opaque handles,
//! revisions and digests only. Never retain a note body or apply a draft on
//! refresh. An uncertain write requires an explicit new read.

use std::{num::NonZeroU64, ops::ControlFlow};

use harw_tui::hosted::HostedConnector as _;
use harw_web::assistant::NotebookCommand as Op;
use harwness_sdk::{
    AssistantNoteRow, AssistantWorkbenchAction as Action, AssistantWorkbenchResult as Outcome,
};
use zeroize::Zeroizing;

use super::*;

mod full;
mod plan;
mod runs;
mod suggestion;
mod targets;
#[cfg(test)]
mod tests;
use plan::{Plan, Step};

const LEASE: Duration = Duration::from_secs(90);

#[derive(Default)]
pub(super) struct Notebook {
    share: Option<Share>,
    rows: Vec<Entry>,
    opened: Option<Entry>,
    reminder: Option<blake3::Hash>,
    next: Option<(String, Action)>,
    // Always a read (query or note id) and digest of its observed page.
    observation: Option<(Action, blake3::Hash)>,
    review: Option<Review>,
    suggested: Option<suggestion::Offer>,
    /// Present only while the host answers with complete notes. It replaces
    /// `next`, `observation` and `review` of the first version.
    full: Option<full::State>,
    /// Present only while runs of a schedule are shown. They have their own
    /// release and replace everything above.
    runs: Option<runs::State>,
}

#[derive(Clone)]
struct Share {
    revision: NonZeroU64,
    writable: bool,
    until: Instant,
}

#[derive(Clone)]
struct Entry {
    id: String,
    revision: u64,
    handle: String,
    protected: bool,
}

struct Change {
    id: String,
    expected: u64,
    delete: bool,
    proof: blake3::Hash,
}

struct Review {
    handle: String,
    change: Change,
    until: Instant,
}

fn stamp(value: &impl serde::Serialize) -> Result<blake3::Hash> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Failure::Invalid)?);
    Ok(blake3::hash(&bytes))
}

fn note(row: &AssistantNoteRow) -> Result<(Entry, Value)> {
    let entry = Entry {
        handle: token()?,
        id: row.id.clone(),
        revision: row.revision,
        protected: row.protected,
    };
    let mut value = serde_json::to_value(row).map_err(|_| Failure::Invalid)?;
    value["revision"] = json!(row.revision.to_string());
    value["handle"] = json!(entry.handle);
    Ok((entry, value))
}

impl Session {
    pub(super) async fn notebook(
        &mut self,
        operation: Op,
        home: &Path,
        access: &BrowserAccess,
    ) -> Result<Value> {
        let deletion = match &operation {
            Op::Delete { review } => Some(review.clone()),
            _ => None,
        };
        let mut book = std::mem::take(&mut self.notebook);
        if !self.permissions.as_ref().is_some_and(|grant| {
            [
                Capability::Discover,
                Capability::ReadConversation,
                Capability::SendMessage,
            ]
            .iter()
            .all(|cap| grant.capabilities.contains(cap))
        }) {
            return Ok(json!({"status":"unavailable"}));
        }
        if matches!(operation, Op::Runs { .. } | Op::SaveRun { .. })
            || (book.runs.is_some() && matches!(operation, Op::More { .. } | Op::Renew {}))
        {
            return self.notebook_runs(&mut book, operation, home).await;
        }
        book.runs = None;
        // A fresh list tries complete notes first. All later steps stay with
        // the version that answered it.
        let operation = match self
            .notebook_full(&mut book, operation, home, access)
            .await?
        {
            ControlFlow::Break(data) => return Ok(data),
            ControlFlow::Continue(operation) => operation,
        };
        let Some(grant) = &self.permissions else {
            return Ok(json!({"status":"unavailable"}));
        };
        let Plan { action, step } =
            if matches!(operation, Op::Suggest { .. } | Op::ConfirmSuggestion { .. }) {
                if self.chat.pending() {
                    return Err(Failure::Review);
                }
                self.suggest(&mut book, operation, home, grant).await?
            } else {
                book.suggested = None;
                book.plan(operation, grant)?
            };
        let writing = action.writes();
        let start = Instant::now();
        if writing {
            if self.chat.pending()
                || book
                    .share
                    .as_ref()
                    .is_none_or(|share| !share.writable || share.until <= start)
            {
                return Err(Failure::Review);
            }
            if self.expires <= start
                || self.grant_until.is_none_or(|until| until <= start)
                || !self.binding.current(home)
            {
                return Err(Failure::Expired);
            }
        }
        if let Some(review) = deletion {
            if !matches!(&action, Action::Delete { .. }) {
                return Err(Failure::Review);
            }
            self.binding
                .authorize(
                    home,
                    &review,
                    access.code.as_deref().ok_or(Failure::Review)?,
                )
                .map_err(|_| Failure::Review)?;
        }
        let revision = book.share.as_ref().map(|share| share.revision);
        let reviewed_until = book.share.as_ref().map(|share| share.until);
        let reply = self
            .client
            .workbench_if_current(
                &self.selection,
                grant.grant_revision,
                revision,
                action.clone(),
                || {
                    self.source.verify().is_ok()
                        && self.binding.current(home)
                        && self.expires > Instant::now()
                        && self.grant_until.is_some_and(|until| until > Instant::now())
                        && reviewed_until.is_none_or(|until| until > Instant::now())
                },
            )
            .await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let reason = Failure::from(error);
                if matches!(reason, Failure::Denied | Failure::Unsupported) {
                    self.refresh_permissions().await?;
                }
                if writing {
                    return Ok(json!({"status":"uncertain"}));
                }
                return match reason {
                    Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                        Ok(json!({"status":"unavailable"}))
                    }
                    _ => Err(reason),
                };
            }
        };
        if reply.instance != grant.instance
            || reply.definition != grant.definition
            || reply.config_revision != grant.config_revision
            || reply.grant_revision != grant.grant_revision
            || reply.expires_at != grant.expires_at
            || book.share.as_ref().is_some_and(|share| {
                share.revision != reply.sharing_revision || share.writable != reply.writable
            })
        {
            return Err(Failure::Changed);
        }
        let deadline = grant_deadline(start, reply.checked_at, reply.expires_at)?;
        self.grant_until = Some(deadline.min(self.grant_until.ok_or(Failure::Changed)?));
        let until = deadline.min(self.expires).min(start + LEASE);
        if until <= Instant::now() && !writing {
            return Err(Failure::Page);
        }
        book.share = Some(Share {
            revision: reply.sharing_revision,
            writable: reply.writable,
            until,
        });
        let mut data = book.project(action, step, reply.result, until)?;
        if let Some(proposal) = book.review.as_ref().filter(|row| row.change.delete) {
            let approval = pairing::Review {
                id: proposal.handle.clone(),
                summary: format!(
                    "UIA {} · Notiz {} in Revision {} löschen",
                    grant.instance.key.instance_id.as_str(),
                    proposal.change.id,
                    proposal.change.expected
                ),
            };
            self.binding
                .reviews(home, vec![approval])
                .map_err(|_| Failure::Review)?;
        }
        if book.observation.is_some() || book.suggested.is_some() {
            data["writable"] = json!(reply.writable);
            data["valid_ms"] = json!(until.saturating_duration_since(start).as_millis());
            self.notebook = book;
        }
        Ok(data)
    }
}

/// Only a digest of the explicitly opened plain owner note leaves this
/// visit. Preview must return the very same message under a fresh grant.
pub(super) struct ReminderNote {
    pub(super) id: String,
    pub(super) revision: u64,
    pub(super) digest: blake3::Hash,
    pub(super) until: Instant,
}

impl Notebook {
    pub(super) fn reminder(self, handle: &str) -> Result<ReminderNote> {
        let until = self.share.ok_or(Failure::Review)?.until;
        let row = self.opened.ok_or(Failure::Review)?;
        if row.handle != handle
            || row.protected
            || self.review.is_some()
            || self
                .full
                .as_ref()
                .map_or(self.observation.is_none(), |full| !full.settled())
            || until <= Instant::now()
        {
            return Err(Failure::Review);
        }
        Ok(ReminderNote {
            id: row.id,
            revision: row.revision,
            digest: self.reminder.ok_or(Failure::Review)?,
            until,
        })
    }

    fn next_page(&mut self, action: Option<Action>) -> Result<Option<String>> {
        let handle = action.as_ref().map(|_| token()).transpose()?;
        self.next = handle.clone().zip(action);
        Ok(handle)
    }

    fn project(
        &mut self,
        action: Action,
        step: Step,
        result: Outcome,
        until: Instant,
    ) -> Result<Value> {
        let proof = stamp(&result)?;
        match step {
            Step::Suggest(draft) => return self.preview_suggestion(result, draft),
            Step::Renew => {
                if self
                    .observation
                    .as_ref()
                    .is_none_or(|(_, expected)| *expected != proof)
                {
                    self.observation = None;
                    return Ok(json!({"status":"changed"}));
                }
                return Ok(json!({"status":"renewed"}));
            }
            Step::Preview(change) => {
                if self.share.as_ref().is_none_or(|share| !share.writable) {
                    return Err(Failure::Review);
                }
                match &result {
                    Outcome::Notes { rows, .. }
                        if change.expected == 0 && !rows.iter().any(|row| row.id == change.id) => {}
                    Outcome::Note { note, .. }
                        if !note.protected
                            && note.id == change.id
                            && note.revision == change.expected
                            && self
                                .observation
                                .as_ref()
                                .is_some_and(|(_, expected)| *expected == proof) => {}
                    _ => {
                        self.observation = None;
                        return Ok(json!({"status":"changed"}));
                    }
                }
                let handle = token()?;
                let data = json!({"status":"review","review":handle,"id":change.id,
                    "expected":change.expected.to_string(),"delete":change.delete});
                self.review = Some(Review {
                    handle,
                    change,
                    until,
                });
                return Ok(data);
            }
            Step::Confirm => {
                self.observation = None;
                return match result {
                    Outcome::Saved {
                        id,
                        revision,
                        current_revision,
                        replay,
                        deleted,
                    } => Ok(json!({
                        "status":"saved","id":id,"revision":revision.to_string(),
                        "current":current_revision.to_string(),"replay":replay,"deleted":deleted,
                    })),
                    Outcome::Conflict {
                        id,
                        current_revision,
                    } => Ok(json!({
                        "status":"conflict","id":id,"current":current_revision.map(|v|v.to_string()),
                    })),
                    Outcome::Protected { id } => Ok(json!({"status":"protected","id":id})),
                    _ => Err(Failure::Unknown),
                };
            }
            Step::Open(expected) => {
                let Outcome::Note { note: row, text } = result else {
                    return Err(Failure::Changed);
                };
                if row.id != expected.id
                    || row.revision != expected.revision
                    || row.protected != expected.protected
                {
                    self.observation = None;
                    return Ok(json!({"status":"changed"}));
                }
                self.observation = Some((action, proof));
                self.rows.clear();
                self.next = None;
                let (entry, data) = note(&row)?;
                self.reminder = (!row.protected
                    && !row.archived
                    && row.author == harw_protocol::uia::AssistantNoteAuthor::Owner
                    && !row.id.starts_with("setup-")
                    && text.len() <= harw_protocol::uia::ASSISTANT_REMINDER_BYTES)
                    .then(|| blake3::hash(text.as_bytes()));
                self.opened = Some(entry);
                return Ok(json!({"status":"note","note":data,"text":text}));
            }
            Step::List => {}
        }
        self.rows.clear();
        self.opened = None;
        self.reminder = None;
        self.observation = Some((action.clone(), proof));
        match (action, result) {
            (
                Action::List {
                    query, archived, ..
                },
                Outcome::Notes { rows, next_offset },
            ) => {
                let mut data = Vec::new();
                for row in rows {
                    let (entry, value) = note(&row)?;
                    self.rows.push(entry);
                    data.push(value);
                }
                let more = self.next_page(next_offset.map(|offset| Action::List {
                    query,
                    archived,
                    offset,
                }))?;
                Ok(json!({"status":"notes","rows":data,"more":more}))
            }
            (Action::Scheduled { .. }, Outcome::Scheduled { rows, next_offset }) => {
                let mut data = Vec::new();
                for row in rows {
                    let mut value = serde_json::to_value(&row).map_err(|_| Failure::Invalid)?;
                    value["revision"] = json!(row.revision.to_string());
                    data.push(value);
                }
                let more =
                    self.next_page(next_offset.map(|offset| Action::Scheduled { offset }))?;
                Ok(json!({"status":"scheduled","rows":data,"more":more}))
            }
            _ => Err(Failure::Changed),
        }
    }
}
