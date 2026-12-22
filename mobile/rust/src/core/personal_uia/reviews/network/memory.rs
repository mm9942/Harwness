use super::super::{
    MobileMemoryAccess as Access, MobileMemoryPickStatus as PickStatus, MobileMemoryRight as Right,
    MobileMemoryRow as Row, MobileMemorySource as Source, MobileSharedMemoryGrant,
    MobileSharedMemoryPurpose as SharedUse, MobileSharedMemoryRecipient, MobileSharedMemoryRecord,
    MobileSharedMemoryRight as SharedRight, MobileSharedMemorySpace,
    MobileSharedMemoryState as SharedState, Pick,
};
use super::{Authority, Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantMemoryAction as Action, AssistantMemoryReply,
    AssistantMemoryResult as Outcome, AssistantMemoryRight as Grant, AssistantMemoryRow,
    AssistantSharedMemoryAction as Shared, AssistantSharedMemoryAssistant,
    AssistantSharedMemoryGrant, AssistantSharedMemoryPurpose as Purpose,
    AssistantSharedMemoryRecord, AssistantSharedMemoryResult as SharedOutcome,
    AssistantSharedMemoryRight as WireRight, AssistantSharedMemorySpace,
    AssistantSharedMemoryState as State,
};
use jiff::{SignedDuration, Timestamp};
use std::{num::NonZeroU64, time::Instant};

/// Longest end this device can request. A grant without an end lasts until
/// the owner withdraws it.
const MAX_GRANT_DAYS: u16 = 90;

pub(super) enum Bound {
    Sources {
        access: Access,
        revision: u64,
        sources: Vec<Source>,
    },
    Rows {
        access: Access,
        rows: Vec<AssistantMemoryRow>,
        next: Option<(String, u16)>,
    },
    /// Spaces and possible recipients of one host reply. Android names a
    /// position and never supplies an instance ID.
    Shared {
        checked: Timestamp,
        spaces: Vec<String>,
        recipients: Vec<AssistantInstanceId>,
    },
    SharedSpace {
        space: String,
        grants: Vec<AssistantSharedMemoryGrant>,
    },
    /// The exact effect and proof the host returned for the preview.
    SharedReview(Box<Shared>),
}

fn selection(
    sources: &[Source],
    expected: u64,
    read: Vec<u32>,
    write: Option<u32>,
) -> Result<Action, Status> {
    if sources.iter().any(|source| source.project) {
        return Err(Status::Denied);
    }
    let source = |index: u32| sources.get(index as usize).ok_or(Status::RefreshRequired);
    let read = read
        .into_iter()
        .map(|idx| Ok(source(idx)?.space.clone()))
        .collect::<Result<Vec<_>, Status>>()?;
    let write = write
        .map(|idx| {
            let target = source(idx)?;
            if !target.writable {
                return Err(Status::Denied);
            }
            Ok(target.space.clone())
        })
        .transpose()?;
    Ok(Action::Select {
        expected,
        read,
        write,
    })
}

fn revoke(row: AssistantMemoryRow, right: Right) -> Result<Action, Status> {
    if row.project {
        return Err(Status::Denied);
    }
    // Grants may be renewed without altering the text. A text revision
    // must never stand in for the reviewed grant on withdrawal.
    let (right, expected) = match right {
        Right::Read => (Grant::Read, row.read_revision),
        Right::Inference => (
            Grant::Inference,
            row.inference_revision.ok_or(Status::Denied)?,
        ),
        Right::Outreach => (
            Grant::Outreach,
            row.outreach_revision.ok_or(Status::Denied)?,
        ),
    };
    Ok(Action::Revoke {
        space: row.space,
        fact: row.fact,
        expected,
        right,
    })
}

/// End of a grant in host time. No days means until the owner withdraws it.
fn grant_end(checked: Timestamp, days: Option<u16>) -> Result<Option<Timestamp>, Status> {
    days.map(|days| {
        if !(1..=MAX_GRANT_DAYS).contains(&days) {
            return Err(Status::Denied);
        }
        checked
            .checked_add(SignedDuration::from_hours(24 * i64::from(days)))
            .map_err(|_| Status::Denied)
    })
    .transpose()
}

fn shared_action(bound: Bound, command: Command) -> Result<Shared, Status> {
    match (bound, command) {
        (
            Bound::Shared { .. } | Bound::SharedSpace { .. } | Bound::SharedReview(_),
            Command::SharedMemory,
        ) => Ok(Shared::Spaces),
        (Bound::Shared { spaces, .. }, Command::OpenShared { space }) => spaces
            .into_iter()
            .nth(space as usize)
            .map(|space| Shared::Space { space })
            .ok_or(Status::RefreshRequired),
        (Bound::Shared { spaces, .. }, Command::CreateShared { space })
            if !spaces.contains(&space) =>
        {
            Ok(Shared::Create { space })
        }
        (
            Bound::Shared {
                checked,
                spaces,
                recipients,
            },
            Command::PreviewSharedGrant {
                space,
                recipient,
                right,
                purpose,
                days,
            },
        ) => {
            // Lessons are a separate right to write, never one to read.
            if right == SharedRight::Read && purpose != SharedUse::Conversation {
                return Err(Status::Denied);
            }
            Ok(Shared::Preview {
                space: spaces
                    .into_iter()
                    .nth(space as usize)
                    .ok_or(Status::RefreshRequired)?,
                instance: recipients
                    .into_iter()
                    .nth(recipient as usize)
                    .ok_or(Status::RefreshRequired)?,
                right: right.into(),
                purpose: purpose.into(),
                expires_at: grant_end(checked, days)?,
            })
        }
        (Bound::SharedSpace { space, grants }, Command::WithdrawShared { grant }) => {
            // Also for an expired or paused grant. Its own revision counts.
            let grant = grants
                .into_iter()
                .nth(grant as usize)
                .ok_or(Status::RefreshRequired)?;
            Ok(Shared::Revoke {
                space,
                instance: grant.instance,
                right: grant.right,
                purpose: grant.purpose,
                expected: grant.revision,
            })
        }
        (Bound::SharedReview(grant), Command::ConfirmSharedGrant) => Ok(*grant),
        _ => Err(Status::Denied),
    }
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (Self::Sources { .. }, Command::Search { query }) => {
                Ok(Action::Search { query, offset: 0 })
            }
            (
                Self::Sources {
                    access,
                    revision,
                    sources,
                },
                Command::Select { read, write },
            ) if access.select => selection(&sources, revision, read, write),
            (Self::Sources { access, .. }, Command::SharedMemory) if access.share => {
                Ok(Action::Shared {
                    action: Shared::Spaces,
                })
            }
            (
                Self::Sources {
                    access, sources, ..
                },
                Command::Create { source, fact, text },
            ) if access.save => {
                let target = sources
                    .into_iter()
                    .nth(source as usize)
                    .ok_or(Status::RefreshRequired)?;
                if target.project || !target.selected_write || !target.writable {
                    return Err(Status::Denied);
                }
                Ok(Action::Save {
                    space: target.space,
                    fact,
                    expected: 0,
                    text,
                })
            }
            (
                Self::Rows {
                    next: Some((query, offset)),
                    ..
                },
                Command::Next,
            ) => Ok(Action::Search { query, offset }),
            (Self::Rows { access, rows, .. }, command) => {
                let row = |index: u32| {
                    rows.into_iter()
                        .nth(index as usize)
                        .ok_or(Status::RefreshRequired)
                };
                match command {
                    Command::Get { index } if access.view => {
                        let row = row(index)?;
                        Ok(Action::Get {
                            space: row.space,
                            fact: row.fact,
                        })
                    }
                    Command::Update { index, text } if access.save => {
                        let row = row(index)?;
                        if row.project || !row.can_save {
                            return Err(Status::Denied);
                        }
                        Ok(Action::Save {
                            space: row.space,
                            fact: row.fact,
                            expected: row.revision,
                            text,
                        })
                    }
                    Command::Forget { index } if access.forget => {
                        let row = row(index)?;
                        if row.project {
                            return Err(Status::Denied);
                        }
                        Ok(Action::Forget {
                            space: row.space,
                            fact: row.fact,
                            expected: row.revision,
                        })
                    }
                    Command::Revoke { index, right } if access.revoke => revoke(row(index)?, right),
                    _ => Err(Status::Denied),
                }
            }
            (
                bound @ (Self::Shared { .. } | Self::SharedSpace { .. } | Self::SharedReview(_)),
                command,
            ) => shared_action(bound, command).map(|action| Action::Shared { action }),
            _ => Err(Status::Denied),
        }
    }
}

impl Authority {
    /// Borrow one approved row for the next message. The page stays usable.
    pub(in crate::core::personal_uia::reviews) fn pick(
        &self,
        index: u32,
        now: Instant,
    ) -> Result<Pick, PickStatus> {
        let (grant, sharing, rows) = self.memory_rows(now).ok_or(PickStatus::RefreshRequired)?;
        let Some(row) = rows.get(index as usize) else {
            return Err(PickStatus::RefreshRequired);
        };
        if row.project || !row.inference {
            return Err(PickStatus::NotApproved);
        }
        Ok(Pick {
            row: row.clone(),
            grant,
            sharing,
            until: self.until,
            stale: false,
        })
    }

    /// Rows of a current memory page with its grant and sharing revision.
    pub(in crate::core::personal_uia::reviews) fn memory_rows(
        &self,
        now: Instant,
    ) -> Option<(NonZeroU64, NonZeroU64, &[AssistantMemoryRow])> {
        match &self.state {
            Binding::Memory(Bound::Rows { rows, .. }) if now < self.until => {
                Some((self.grant, self.sharing?, rows.as_slice()))
            }
            _ => None,
        }
    }
}

impl From<SharedRight> for WireRight {
    fn from(right: SharedRight) -> Self {
        match right {
            SharedRight::Read => Self::Read,
            SharedRight::Write => Self::Write,
        }
    }
}

impl From<WireRight> for SharedRight {
    fn from(right: WireRight) -> Self {
        match right {
            WireRight::Read => Self::Read,
            WireRight::Write => Self::Write,
        }
    }
}

impl From<SharedUse> for Purpose {
    fn from(purpose: SharedUse) -> Self {
        match purpose {
            SharedUse::Conversation => Self::Conversation,
            SharedUse::Lessons => Self::Lessons,
        }
    }
}

impl From<Purpose> for SharedUse {
    fn from(purpose: Purpose) -> Self {
        match purpose {
            Purpose::Conversation => Self::Conversation,
            Purpose::Lessons => Self::Lessons,
        }
    }
}

impl From<State> for SharedState {
    fn from(state: State) -> Self {
        match state {
            State::Active => Self::Active,
            State::Expired => Self::Expired,
            State::Paused => Self::Paused,
            State::Unavailable => Self::Unavailable,
            State::ModelChanged => Self::ModelChanged,
        }
    }
}

impl From<AssistantSharedMemorySpace> for MobileSharedMemorySpace {
    fn from(row: AssistantSharedMemorySpace) -> Self {
        Self {
            space: row.space,
            records: row.records,
            readers: row.readers,
            writers: row.writers,
        }
    }
}

impl From<&AssistantSharedMemoryAssistant> for MobileSharedMemoryRecipient {
    fn from(row: &AssistantSharedMemoryAssistant) -> Self {
        Self {
            instance: row.instance.as_str().to_owned(),
            active: row.active,
            provider: row.provider.clone(),
            model: row.model.clone(),
        }
    }
}

impl From<&AssistantSharedMemoryGrant> for MobileSharedMemoryGrant {
    fn from(row: &AssistantSharedMemoryGrant) -> Self {
        Self {
            instance: row.instance.as_str().to_owned(),
            right: row.right.into(),
            purpose: row.purpose.into(),
            revision: row.revision,
            expires_at: row.expires_at.map(|end| end.to_string()),
            state: row.state.into(),
            provider: row.provider.clone(),
            model: row.model.clone(),
        }
    }
}

impl From<AssistantSharedMemoryRecord> for MobileSharedMemoryRecord {
    fn from(row: AssistantSharedMemoryRecord) -> Self {
        Self {
            fact: row.fact,
            revision: row.revision,
            updated: row.updated.to_string(),
            author: row.author.as_str().to_owned(),
            purpose: row.purpose.into(),
        }
    }
}

fn project_shared(result: SharedOutcome, checked: Timestamp) -> Result<(View, Bound), Status> {
    match result {
        SharedOutcome::Spaces {
            revision,
            rows,
            assistants,
        } => {
            let view = View::SharedMemory {
                revision,
                spaces: rows.iter().cloned().map(Into::into).collect(),
                recipients: assistants.iter().map(Into::into).collect(),
            };
            let next = Bound::Shared {
                checked,
                spaces: rows.into_iter().map(|row| row.space).collect(),
                recipients: assistants.into_iter().map(|row| row.instance).collect(),
            };
            Ok((view, next))
        }
        SharedOutcome::Space {
            space,
            grants,
            records,
        } => {
            let next = Bound::SharedSpace {
                space: space.space.clone(),
                grants: grants.clone(),
            };
            let view = View::SharedSpace {
                space: space.into(),
                grants: grants.iter().map(Into::into).collect(),
                records: records.into_iter().map(Into::into).collect(),
            };
            Ok((view, next))
        }
        SharedOutcome::Preview {
            space,
            instance,
            right,
            purpose,
            expires_at,
            provider,
            model,
            records,
            current_revision,
            proof,
        } => {
            let view = View::SharedPreview {
                space: space.clone(),
                instance: instance.as_str().to_owned(),
                right: right.into(),
                purpose: purpose.into(),
                expires_at: expires_at.map(|end| end.to_string()),
                provider,
                model,
                records: records.into_iter().map(Into::into).collect(),
                replaces: current_revision,
            };
            let next = Bound::SharedReview(Box::new(Shared::Grant {
                space,
                instance,
                right,
                purpose,
                expires_at,
                proof,
            }));
            Ok((view, next))
        }
        // This device never asks for the text of a shared record.
        SharedOutcome::Record { .. } => Err(Status::Unavailable),
    }
}

impl From<AssistantMemoryRow> for Row {
    fn from(row: AssistantMemoryRow) -> Self {
        Self {
            space: row.space,
            fact: row.fact,
            project: row.project,
            revision: row.revision,
            updated: row.updated.to_string(),
            inference: row.inference,
            outreach: row.outreach,
            read_revision: row.read_revision,
            inference_revision: row.inference_revision,
            outreach_revision: row.outreach_revision,
            can_save: row.can_save && !row.project,
        }
    }
}

/// `share` is true only if this exact visit negotiated the shared memory
/// extension. It is never inferred from another right or a failed request.
pub(super) fn project(
    reply: AssistantMemoryReply,
    query: Option<String>,
    share: bool,
) -> Result<Projection, Status> {
    let mut access = Access {
        view: reply.access.view,
        save: reply.access.save,
        forget: reply.access.forget,
        select: reply.access.select,
        revoke: reply.access.revoke,
        share,
    };
    let (result, next) = match reply.result {
        Outcome::Overview {
            sources,
            can_select,
            revision,
            read,
            write,
        } => {
            access.select &= can_select && !sources.iter().any(|source| source.project);
            let sources = sources
                .into_iter()
                .map(|source| Source {
                    read_position: read
                        .iter()
                        .position(|name| name == &source.space)
                        .and_then(|i| u32::try_from(i).ok()),
                    selected_write: write.as_ref() == Some(&source.space),
                    space: source.space,
                    project: source.project,
                    shared: source.shared,
                    online: source.online,
                    writable: source.writable && !source.project,
                })
                .collect::<Vec<_>>();
            let next = Bound::Sources {
                access,
                revision,
                sources: sources.clone(),
            };
            (
                View::Sources {
                    partial: reply.partial,
                    access,
                    revision,
                    sources,
                },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Records { rows, next_offset } => {
            let query = query.ok_or(Status::Unavailable)?;
            let shown = rows.iter().cloned().map(Into::into).collect();
            let next = Bound::Rows {
                access,
                rows,
                next: next_offset.map(|offset| (query, offset)),
            };
            (
                View::Records {
                    partial: reply.partial,
                    access,
                    rows: shown,
                    more: next_offset.is_some(),
                },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Record { row, text } => {
            let shown = row.clone().into();
            let next = Bound::Rows {
                access,
                rows: vec![row],
                next: None,
            };
            (
                View::Record {
                    access,
                    row: shown,
                    text,
                },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Changed { revision, replay } => (View::Applied { revision, replay }, None),
        Outcome::Conflict { current_revision } => (View::Conflict { current_revision }, None),
        Outcome::Shared { result } if share => {
            let (view, next) = project_shared(result, reply.checked_at)?;
            (view, Some(Binding::Memory(next)))
        }
        Outcome::Shared { .. } | Outcome::Profile { .. } => {
            return Err(Status::Unavailable);
        }
    };
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(reply.sharing_revision),
        lifetime: valid_interval(reply.checked_at, reply.expires_at),
        result,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn metadata() -> Bound {
        Bound::Rows {
            access: Access {
                view: false,
                save: false,
                forget: true,
                select: false,
                revoke: true,
                share: false,
            },
            rows: vec![AssistantMemoryRow {
                space: "shared".into(),
                project: false,
                fact: "food".into(),
                revision: 4,
                updated: Timestamp::UNIX_EPOCH,
                can_save: false,
                inference: false,
                outreach: true,
                read_revision: 7,
                inference_revision: None,
                outreach_revision: Some(9),
            }],
            next: Some(("reviewed query".into(), 16)),
        }
    }

    #[test]
    fn project_metadata_cannot_be_modified_by_wider_device_rights() {
        let project = || {
            let mut rows = metadata();
            if let Bound::Rows { access, rows, .. } = &mut rows {
                access.view = true;
                access.save = true;
                for row in rows {
                    row.project = true;
                    row.can_save = true;
                }
            }
            rows
        };
        assert!(project().action(Command::Get { index: 0 }).is_ok());
        assert!(
            project()
                .action(Command::Update {
                    index: 0,
                    text: "new".into()
                })
                .is_err()
        );
        assert!(project().action(Command::Forget { index: 0 }).is_err());
        assert!(
            project()
                .action(Command::Revoke {
                    index: 0,
                    right: Right::Read
                })
                .is_err()
        );
    }

    #[test]
    fn metadata_access_never_unlocks_text_or_unreviewed_grant() {
        assert!(metadata().action(Command::Get { index: 0 }).is_err());
        assert!(metadata().action(Command::Forget { index: 1 }).is_err());
        assert!(matches!(
            metadata().action(Command::Forget { index: 0 }),
            Ok(Action::Forget { expected: 4, .. })
        ));
        let withdraw = |right| metadata().action(Command::Revoke { index: 0, right });
        assert!(withdraw(Right::Inference).is_err());
        assert!(matches!(
            withdraw(Right::Outreach),
            Ok(Action::Revoke { expected: 9, .. })
        ));
        assert!(matches!(
            withdraw(Right::Read),
            Ok(Action::Revoke { expected: 7, .. })
        ));
        assert!(
            matches!(metadata().action(Command::Next),Ok(Action::Search {query,offset:16}) if query=="reviewed query")
        );
    }

    /// One approved private row, then the same row as `change` leaves it.
    fn page(until: Instant, change: impl FnOnce(&mut AssistantMemoryRow)) -> Authority {
        let mut state = metadata();
        if let Bound::Rows { access, rows, .. } = &mut state {
            access.view = true;
            rows[0].inference = true;
            rows[0].inference_revision = Some(8);
            let mut second = rows[0].clone();
            change(&mut second);
            rows.push(second);
        }
        Authority {
            grant: NonZeroU64::MIN,
            sharing: Some(NonZeroU64::MIN),
            until,
            state: Binding::Memory(state),
        }
    }

    #[test]
    fn picking_an_approved_row_leaves_its_page_usable() {
        let now = Instant::now();
        let until = now + Duration::from_secs(5);
        let page = page(until, |_| {});
        assert!(page.pick(0, now).is_ok_and(|pick| {
            pick.row.space == "shared"
                && pick.row.fact == "food"
                && pick.row.revision == 4
                && pick.until == until
                && !pick.stale
        }));
        assert!(matches!(
            page.resolve(Command::Get { index: 0 }, now),
            Ok(super::super::Action::Memory(Action::Get { fact, .. })) if fact == "food"
        ));
    }

    #[test]
    fn only_an_approved_row_of_a_current_page_can_be_picked() {
        let now = Instant::now();
        let until = now + Duration::from_secs(5);
        let status = |page: &Authority, index, now| page.pick(index, now).err();
        let project = page(until, |row| row.project = true);
        assert_eq!(status(&project, 0, now), None);
        assert_eq!(status(&project, 1, now), Some(PickStatus::NotApproved));
        let withdrawn = page(until, |row| row.inference = false);
        assert_eq!(status(&withdrawn, 1, now), Some(PickStatus::NotApproved));
        for (index, now) in [(2, now), (0, until)] {
            assert_eq!(
                status(&project, index, now),
                Some(PickStatus::RefreshRequired)
            );
        }
        let mut unshared = page(until, |_| {});
        unshared.sharing = None;
        assert_eq!(status(&unshared, 0, now), Some(PickStatus::RefreshRequired));
        let mut overview = page(until, |_| {});
        overview.state = Binding::Memory(sources(false));
        assert_eq!(status(&overview, 0, now), Some(PickStatus::RefreshRequired));
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn sources(share: bool) -> Bound {
        Bound::Sources {
            access: Access {
                view: true,
                save: true,
                forget: true,
                select: true,
                revoke: true,
                share,
            },
            revision: 1,
            sources: vec![],
        }
    }

    fn spaces(checked: Timestamp) -> Result<Bound, Box<dyn std::error::Error>> {
        let (_, next) = project_shared(
            SharedOutcome::Spaces {
                revision: 3,
                rows: vec![AssistantSharedMemorySpace {
                    space: "house".into(),
                    records: 0,
                    readers: 0,
                    writers: 0,
                }],
                assistants: vec![AssistantSharedMemoryAssistant {
                    instance: AssistantInstanceId::parse("research")?,
                    active: true,
                    provider: None,
                    model: None,
                }],
            },
            checked,
        )
        .map_err(|_| "shared spaces were refused")?;
        Ok(next)
    }

    fn preview(right: SharedRight, purpose: SharedUse, days: Option<u16>) -> Command {
        Command::PreviewSharedGrant {
            space: 0,
            recipient: 0,
            right,
            purpose,
            days,
        }
    }

    #[test]
    fn shared_memory_stays_hidden_without_the_negotiated_extension() {
        assert!(sources(false).action(Command::SharedMemory).is_err());
        assert!(metadata().action(Command::SharedMemory).is_err());
        assert!(matches!(
            sources(true).action(Command::SharedMemory),
            Ok(Action::Shared {
                action: Shared::Spaces
            })
        ));
        for bound in [sources(true), metadata()] {
            assert!(bound.action(Command::ConfirmSharedGrant).is_err());
        }
    }

    #[test]
    fn a_shared_preview_names_one_observed_recipient_and_one_right() -> TestResult {
        let checked = Timestamp::now();
        for (right, purpose, expected) in [
            (SharedRight::Read, SharedUse::Conversation, WireRight::Read),
            (SharedRight::Write, SharedUse::Lessons, WireRight::Write),
        ] {
            let end = checked.checked_add(SignedDuration::from_hours(7 * 24))?;
            assert!(matches!(
                spaces(checked)?.action(preview(right, purpose, Some(7))),
                Ok(Action::Shared {
                    action: Shared::Preview { space, instance, right, expires_at, .. }
                }) if space == "house" && instance.as_str() == "research"
                    && right == expected && expires_at == Some(end)
            ));
        }
        let read = |days| preview(SharedRight::Read, SharedUse::Conversation, days);
        assert!(matches!(
            spaces(checked)?.action(read(None)),
            Ok(Action::Shared {
                action: Shared::Preview {
                    expires_at: None,
                    ..
                }
            })
        ));
        for days in [0, MAX_GRANT_DAYS + 1] {
            assert!(spaces(checked)?.action(read(Some(days))).is_err());
        }
        assert!(
            spaces(checked)?
                .action(preview(SharedRight::Read, SharedUse::Lessons, None))
                .is_err()
        );
        for (space, recipient) in [(1, 0), (0, 1)] {
            assert!(matches!(
                spaces(checked)?.action(Command::PreviewSharedGrant {
                    space,
                    recipient,
                    right: SharedRight::Read,
                    purpose: SharedUse::Conversation,
                    days: None,
                }),
                Err(Status::RefreshRequired)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_shared_list_cannot_confirm_or_change_private_entries() -> TestResult {
        let now = Timestamp::now();
        for command in [
            Command::ConfirmSharedGrant,
            Command::Forget { index: 0 },
            Command::WithdrawShared { grant: 0 },
            Command::CreateShared {
                space: "house".into(),
            },
        ] {
            assert!(spaces(now)?.action(command).is_err());
        }
        assert!(matches!(
            spaces(now)?.action(Command::CreateShared { space: "garden".into() }),
            Ok(Action::Shared { action: Shared::Create { space } }) if space == "garden"
        ));
        assert!(matches!(
            spaces(now)?.action(Command::OpenShared { space: 1 }),
            Err(Status::RefreshRequired)
        ));
        Ok(())
    }

    #[test]
    fn an_expired_shared_grant_is_withdrawn_with_its_own_revision() -> TestResult {
        let now = Timestamp::now();
        let bound = || -> Result<Bound, Box<dyn std::error::Error>> {
            Ok(Bound::SharedSpace {
                space: "house".into(),
                grants: vec![AssistantSharedMemoryGrant {
                    instance: AssistantInstanceId::parse("research")?,
                    right: WireRight::Write,
                    purpose: Purpose::Lessons,
                    revision: 8,
                    expires_at: Some(now),
                    state: State::Expired,
                    provider: None,
                    model: None,
                }],
            })
        };
        assert!(matches!(
            bound()?.action(Command::WithdrawShared { grant: 0 }),
            Ok(Action::Shared {
                action: Shared::Revoke {
                    right: WireRight::Write,
                    purpose: Purpose::Lessons,
                    expected: 8,
                    ..
                }
            })
        ));
        assert!(matches!(
            bound()?.action(Command::WithdrawShared { grant: 1 }),
            Err(Status::RefreshRequired)
        ));
        Ok(())
    }

    #[test]
    fn confirming_repeats_the_exact_host_effect_and_proof() -> TestResult {
        let now = Timestamp::now();
        let proof = harw_types::ContentDigest::of(b"proof");
        let effect = SharedOutcome::Preview {
            space: "house".into(),
            instance: AssistantInstanceId::parse("research")?,
            right: WireRight::Read,
            purpose: Purpose::Conversation,
            expires_at: Some(now),
            provider: Some("local".into()),
            model: Some("small".into()),
            records: vec![],
            current_revision: Some(4),
            proof,
        };
        let (view, next) =
            project_shared(effect, now).map_err(|_| "the shared preview was refused")?;
        assert!(matches!(
            view,
            View::SharedPreview { right: SharedRight::Read, replaces: Some(4), records, .. }
                if records.is_empty()
        ));
        let expected = Action::Shared {
            action: Shared::Grant {
                space: "house".into(),
                instance: AssistantInstanceId::parse("research")?,
                right: WireRight::Read,
                purpose: Purpose::Conversation,
                expires_at: Some(now),
                proof,
            },
        };
        assert!(next.action(Command::ConfirmSharedGrant) == Ok(expected));
        Ok(())
    }
}
