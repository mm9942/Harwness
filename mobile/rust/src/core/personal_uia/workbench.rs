//! Optional, explicit owner-shared notes and schedules. A one-use native
//! review pins the grant, sharing policy and selected row. The UI can never
//! supply the expected revision or substitute a different object for an edit.
use std::sync::Arc;

use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};

#[cfg(feature = "onion")]
use {
    super::PersonalUiaReader,
    harw_protocol::uia::{
        AssistantNoteAuthor, AssistantNoteRow, AssistantPermissionsRequest, AssistantScheduleKind,
        AssistantScheduleRow, AssistantScheduleStatus, AssistantWorkbenchAction as Action,
        AssistantWorkbenchReply, AssistantWorkbenchRequest, AssistantWorkbenchResult as Outcome,
    },
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaWorkbenchCommand {
    Notes { query: String, archived: bool },
    Scheduled,
    Next,
    Open { index: u32 },
    Create { id: String, text: String },
    Save { text: String },
    Delete,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaWorkbenchResult {
    Notes {
        rows: Vec<MobilePersonalUiaNote>,
        more: bool,
    },
    Note {
        note: MobilePersonalUiaNote,
        text: String,
    },
    Saved {
        id: String,
        revision: u64,
        current_revision: u64,
        replay: bool,
        deleted: bool,
    },
    Conflict {
        id: String,
        current_revision: Option<u64>,
    },
    Protected {
        id: String,
    },
    Scheduled {
        rows: Vec<MobilePersonalUiaSchedule>,
        more: bool,
    },
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaNote {
    pub id: String,
    pub revision: u64,
    pub title: Option<String>,
    pub excerpt: String,
    pub assistant_authored: bool,
    pub updated_at: String,
    pub archived: bool,
    pub pinned: bool,
    pub read_only: bool,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaScheduleKind {
    Reminder,
    Research,
    SetupHealth,
    PersonaAnniversary,
}

#[derive(uniffi::Enum)]
pub enum MobilePersonalUiaScheduleStatus {
    Scheduled,
    Paused,
    Cancelled,
    Finished,
    Expired,
    SourceChanged,
    Revoked,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSchedule {
    pub id: String,
    pub revision: u64,
    pub kind: MobilePersonalUiaScheduleKind,
    pub status: MobilePersonalUiaScheduleStatus,
    pub next_due: Option<String>,
    pub expires_at: String,
    pub time_zone: String,
    pub runs: u16,
    pub last_run_at: Option<String>,
    pub last_change: Option<bool>,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaWorkbench {
    pub status: Status,
    pub valid_for_millis: u64,
    pub grant_revision: Option<u64>,
    pub sharing_revision: Option<u64>,
    pub expires_at: Option<String>,
    pub writable: bool,
    pub result: Option<MobilePersonalUiaWorkbenchResult>,
    pub review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
}

#[derive(uniffi::Object)]
pub struct MobilePersonalUiaWorkbenchReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    saved: Mutex<Option<Binding>>,
}

#[cfg(feature = "onion")]
struct Binding {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    valid_until: Instant,
    writable: bool,
    page: Page,
}

#[cfg(feature = "onion")]
enum Page {
    Notes {
        query: String,
        archived: bool,
        ids: Vec<String>,
        next: Option<u16>,
    },
    Note {
        id: String,
        revision: u64,
        protected: bool,
    },
    Scheduled {
        next: Option<u16>,
    },
}

#[cfg(feature = "onion")]
impl Binding {
    fn action(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        now: Instant,
    ) -> Result<Action, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        if now >= self.valid_until {
            return Err(Status::RefreshRequired);
        }
        match (&self.page, command) {
            (
                Page::Notes {
                    query,
                    archived,
                    next: Some(offset),
                    ..
                },
                Command::Next,
            ) => Ok(Action::List {
                query: query.clone(),
                archived: *archived,
                offset: *offset,
            }),
            (Page::Scheduled { next: Some(offset) }, Command::Next) => {
                Ok(Action::Scheduled { offset: *offset })
            }
            (Page::Notes { ids, .. }, Command::Open { index }) => {
                let index = usize::try_from(index).map_err(|_| Status::RefreshRequired)?;
                Ok(Action::Get {
                    id: ids.get(index).ok_or(Status::RefreshRequired)?.clone(),
                })
            }
            (Page::Notes { .. }, Command::Create { id, text }) if self.writable => {
                Ok(Action::Save {
                    id,
                    expected: 0,
                    text,
                })
            }
            (
                Page::Note {
                    id,
                    revision,
                    protected: false,
                },
                Command::Save { text },
            ) if self.writable => Ok(Action::Save {
                id: id.clone(),
                expected: *revision,
                text,
            }),
            (
                Page::Note {
                    id,
                    revision,
                    protected: false,
                },
                Command::Delete,
            ) if self.writable => Ok(Action::Delete {
                id: id.clone(),
                expected: *revision,
            }),
            (_, Command::Create { .. } | Command::Save { .. } | Command::Delete) => {
                Err(Status::Denied)
            }
            _ => Err(Status::RefreshRequired),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantNoteRow> for MobilePersonalUiaNote {
    fn from(row: AssistantNoteRow) -> Self {
        let assistant_authored = matches!(row.author, AssistantNoteAuthor::Assistant);
        Self {
            id: row.id,
            revision: row.revision,
            title: row.title,
            excerpt: row.excerpt,
            assistant_authored,
            updated_at: row.updated_at.to_string(),
            archived: row.archived,
            pinned: row.pinned,
            read_only: row.protected || assistant_authored || row.archived,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantScheduleRow> for MobilePersonalUiaSchedule {
    fn from(row: AssistantScheduleRow) -> Self {
        use AssistantScheduleKind as Kind;
        use AssistantScheduleStatus as State;
        use MobilePersonalUiaScheduleKind as MobileKind;
        use MobilePersonalUiaScheduleStatus as MobileState;
        Self {
            id: row.id,
            revision: row.revision,
            kind: match row.kind {
                Kind::Reminder => MobileKind::Reminder,
                Kind::Research => MobileKind::Research,
                Kind::SetupHealth => MobileKind::SetupHealth,
                Kind::PersonaAnniversary => MobileKind::PersonaAnniversary,
            },
            status: match row.status {
                State::Scheduled => MobileState::Scheduled,
                State::Paused => MobileState::Paused,
                State::Cancelled => MobileState::Cancelled,
                State::Finished => MobileState::Finished,
                State::Expired => MobileState::Expired,
                State::SourceChanged => MobileState::SourceChanged,
                State::Revoked => MobileState::Revoked,
            },
            next_due: row.next_due.map(|time| time.to_string()),
            expires_at: row.expires_at.to_string(),
            time_zone: row.time_zone,
            runs: row.runs,
            last_run_at: row.last_run_at.map(|time| time.to_string()),
            last_change: row.last_change,
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn reviewed_workbench(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchCommand as Command;
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, action, until) = if let Some(review) = review {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
                return Err(Status::RefreshRequired);
            }
            let saved = review
                .saved
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .ok_or(Status::RefreshRequired)?;
            (
                saved.grant,
                Some(saved.sharing),
                saved.action(command, started)?,
                Some(saved.valid_until),
            )
        } else {
            // Only a new read is allowed to widen from the prior sharing
            // revision. It obtains a fresh device grant before discovery.
            let initial = match command {
                Command::Notes { query, archived } => Action::List {
                    query,
                    archived,
                    offset: 0,
                },
                Command::Scheduled => Action::Scheduled { offset: 0 },
                _ => return Err(Status::RefreshRequired),
            };
            let permissions = self
                .exchange_permissions(
                    AssistantPermissionsRequest {
                        instance: self.reader.expected.clone(),
                        definition: self.definition.clone(),
                        config_revision: self.config_revision,
                    },
                    false,
                )
                .await?;
            (permissions.grant_revision, None, initial, None)
        };
        let request = AssistantWorkbenchRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let writing = request.action.writes();
        let list = match &request.action {
            Action::List {
                query, archived, ..
            } => Some((query.clone(), *archived)),
            _ => None,
        };
        let reply = self.exchange_workbench(request, (writing, until)).await?;
        self.project_workbench(started, list, reply)
    }

    fn project_workbench(
        &self,
        started: Instant,
        list: Option<(String, bool)>,
        reply: AssistantWorkbenchReply,
    ) -> Result<MobilePersonalUiaWorkbench, Status> {
        use MobilePersonalUiaWorkbenchResult as View;
        let valid_for_millis =
            super::valid_interval(reply.checked_at, reply.expires_at).min(90_000);
        let valid_until = started + Duration::from_millis(valid_for_millis);
        let (result, page) = match reply.result {
            Outcome::Notes { rows, next_offset } => {
                let (query, archived) = list.ok_or(Status::Unavailable)?;
                let ids = rows.iter().map(|row| row.id.clone()).collect();
                (
                    View::Notes {
                        rows: rows.into_iter().map(Into::into).collect(),
                        more: next_offset.is_some(),
                    },
                    Some(Page::Notes {
                        query,
                        archived,
                        ids,
                        next: next_offset,
                    }),
                )
            }
            Outcome::Scheduled { rows, next_offset } => (
                View::Scheduled {
                    rows: rows.into_iter().map(Into::into).collect(),
                    more: next_offset.is_some(),
                },
                Some(Page::Scheduled { next: next_offset }),
            ),
            Outcome::Note { note, text } => {
                let note = MobilePersonalUiaNote::from(note);
                let page = Page::Note {
                    id: note.id.clone(),
                    revision: note.revision,
                    protected: note.read_only,
                };
                (View::Note { note, text }, Some(page))
            }
            Outcome::Saved {
                id,
                revision,
                current_revision,
                replay,
                deleted,
            } => (
                View::Saved {
                    id,
                    revision,
                    current_revision,
                    replay,
                    deleted,
                },
                None,
            ),
            Outcome::Conflict {
                id,
                current_revision,
            } => (
                View::Conflict {
                    id,
                    current_revision,
                },
                None,
            ),
            Outcome::Protected { id } => (View::Protected { id }, None),
        };
        if Instant::now() >= valid_until {
            return Err(if matches!(result, View::Saved { .. }) {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        let review = page.map(|page| {
            Arc::new(MobilePersonalUiaWorkbenchReview {
                reader: Arc::downgrade(&self.reader),
                saved: Mutex::new(Some(Binding {
                    grant: reply.grant_revision,
                    sharing: reply.sharing_revision,
                    valid_until,
                    writable: reply.writable,
                    page,
                })),
            })
        });
        Ok(MobilePersonalUiaWorkbench {
            status: Status::Ready,
            valid_for_millis,
            grant_revision: Some(reply.grant_revision.get()),
            sharing_revision: Some(reply.sharing_revision.get()),
            expires_at: Some(reply.expires_at.to_string()),
            writable: reply.writable,
            result: Some(result),
            review,
        })
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn workbench(
        &self,
        command: MobilePersonalUiaWorkbenchCommand,
        review: Option<Arc<MobilePersonalUiaWorkbenchReview>>,
    ) -> MobilePersonalUiaWorkbench {
        #[cfg(feature = "onion")]
        let status = match self.reviewed_workbench(command, review).await {
            Ok(view) => return view,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, review);
            Status::Unsupported
        };
        MobilePersonalUiaWorkbench {
            status,
            valid_for_millis: 0,
            grant_revision: None,
            sharing_revision: None,
            expires_at: None,
            writable: false,
            result: None,
            review: None,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use MobilePersonalUiaWorkbenchCommand as Command;

    fn review(page: Page, writable: bool) -> Binding {
        Binding {
            grant: NonZeroU64::MIN,
            sharing: NonZeroU64::MIN,
            valid_until: Instant::now() + Duration::from_secs(90),
            writable,
            page,
        }
    }

    #[test]
    fn only_a_fresh_unprotected_writable_note_can_change_its_exact_revision() {
        for (writable, protected) in [(true, false), (false, false), (true, true)] {
            let item = review(
                Page::Note {
                    id: "original".into(),
                    revision: 17,
                    protected,
                },
                writable,
            );
            let now = Instant::now();
            let save = || Command::Save { text: "new".into() };
            assert!(item.action(save(), item.valid_until).is_err());
            assert!(item.action(Command::Delete, item.valid_until).is_err());
            assert!(
                item.action(
                    Command::Create {
                        id: "other".into(),
                        text: "new".into()
                    },
                    now
                )
                .is_err()
            );
            if writable && !protected {
                assert!(
                    matches!(item.action(save(), now), Ok(Action::Save { id, expected: 17, text })
                    if id == "original" && text == "new")
                );
                assert!(
                    matches!(item.action(Command::Delete, now), Ok(Action::Delete { id, expected: 17 })
                    if id == "original")
                );
            } else {
                assert!(item.action(save(), now).is_err());
                assert!(item.action(Command::Delete, now).is_err());
            }
        }
    }

    #[test]
    fn page_navigation_pins_filters_offsets_and_returned_ids() {
        let listing = review(
            Page::Notes {
                query: "needle".into(),
                archived: true,
                ids: vec!["a".into(), "b".into()],
                next: Some(20),
            },
            false,
        );
        let now = Instant::now();
        assert!(matches!(listing.action(Command::Next, now),
            Ok(Action::List { query, archived: true, offset: 20 }) if query == "needle"));
        assert!(
            matches!(listing.action(Command::Open { index: 1 }, now), Ok(Action::Get { id }) if id == "b")
        );
        assert!(listing.action(Command::Open { index: 2 }, now).is_err());
        assert!(
            listing
                .action(
                    Command::Create {
                        id: "c".into(),
                        text: "test".into()
                    },
                    now
                )
                .is_err()
        );
        let schedule = review(Page::Scheduled { next: None }, true);
        assert!(schedule.action(Command::Next, now).is_err());
        assert!(schedule.action(Command::Open { index: 0 }, now).is_err());
        assert!(schedule.action(Command::Delete, now).is_err());
    }
}
