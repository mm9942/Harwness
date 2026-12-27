#[cfg(feature = "local-host")]
use super::super::MobilePersonalUiaOwnerReview;
use super::super::{
    MobileMemoryAccess as Access, MobileMemoryDisclosure, MobileMemoryGrantProposal,
    MobileMemoryGrantRight as DeviceRight, MobileMemoryGrantRow, MobileMemoryGrantState,
    MobileMemoryHeldRight, MobileMemoryLearning, MobileMemoryPickStatus as PickStatus,
    MobileMemoryPreset, MobileMemoryProcessor, MobileMemoryProfile,
    MobileMemoryProfileChoice as Choice, MobileMemoryProfileScope as Scope,
    MobileMemoryProfileSource, MobileMemoryReleaseProcessor as ReleaseProcessor,
    MobileMemoryReleaseRow, MobileMemoryReleases, MobileMemoryRetention,
    MobileMemoryRight as Right, MobileMemoryRow as Row, MobileMemorySettingsRow,
    MobileMemorySource as Source, MobileMemorySourceKind, MobileMemorySourceResidence,
    MobileMemoryTranscriptResidence, MobileSharedMemoryGrant,
    MobileSharedMemoryPurpose as SharedUse, MobileSharedMemoryRecipient, MobileSharedMemoryRecord,
    MobileSharedMemoryRight as SharedRight, MobileSharedMemorySpace,
    MobileSharedMemoryState as SharedState, Pick,
};
use super::{
    Authority, Binding, Command, MobilePersonalUiaVisit, Projection, Status, View, valid_interval,
};
#[cfg(feature = "local-host")]
use crate::device_memory::{
    DeviceMemoryStore, MobileDeviceMemoryError, MobileDeviceMemoryOrigin, MobileDeviceMemoryRow,
    MobileDeviceMemorySpace,
};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantMemoryAction as Action, AssistantMemoryDisclosure,
    AssistantMemoryGrantAction as Rights, AssistantMemoryGrantOffer as Offer,
    AssistantMemoryGrantProposal, AssistantMemoryGrantResult as RightsOutcome,
    AssistantMemoryGrantRight as WireDeviceRight, AssistantMemoryGrantRow,
    AssistantMemoryGrantState, AssistantMemoryHeldRight, AssistantMemoryLearning,
    AssistantMemoryNarrowing as Narrowing, AssistantMemoryPreset, AssistantMemoryProcessor,
    AssistantMemoryProfileAction as Profile, AssistantMemoryProfileView,
    AssistantMemoryReleaseAction as Release, AssistantMemoryReleaseOffer as ReleaseOffer,
    AssistantMemoryReleaseProcessor as WireProcessor, AssistantMemoryReleaseResult as Releases,
    AssistantMemoryReleaseRow, AssistantMemoryReply, AssistantMemoryRequest,
    AssistantMemoryResult as Outcome, AssistantMemoryRetention, AssistantMemoryRight as Grant,
    AssistantMemoryRow, AssistantMemorySettingsAction as Settings,
    AssistantMemorySettingsResult as SettingsOutcome, AssistantMemorySettingsRow,
    AssistantMemorySourceKind, AssistantMemorySourceResidence,
    AssistantMemorySpaceSettings as Rules, AssistantSharedMemoryAction as Shared,
    AssistantSharedMemoryAssistant, AssistantSharedMemoryGrant,
    AssistantSharedMemoryPurpose as Purpose, AssistantSharedMemoryRecord,
    AssistantSharedMemoryResult as SharedOutcome, AssistantSharedMemoryRight as WireRight,
    AssistantSharedMemorySpace, AssistantSharedMemoryState as State, AssistantTranscriptResidence,
};
use harw_session_remote::AssistantMemoryExtensions as Extensions;
use harw_types::{ContentDigest, DeviceId};
use jiff::{SignedDuration, Timestamp};
#[cfg(feature = "local-host")]
use std::sync::Arc;
use std::{num::NonZeroU64, time::Instant};
#[cfg(feature = "local-host")]
use zeroize::Zeroizing;

/// Longest end this device can request. A grant without an end lasts until
/// the owner withdraws it.
const MAX_GRANT_DAYS: u16 = 90;

pub(super) enum Bound {
    Sources {
        complete: bool,
        access: Access,
        revision: u64,
        sources: Vec<Source>,
    },
    /// Exact host preview, consumed only by explicit confirmation.
    RescanReview {
        space: String,
        expected: u64,
        proof: ContentDigest,
    },
    /// Only this proof may be used to read an in-flight rescan.
    RescanPending {
        proof: ContentDigest,
    },
    /// A separate mode and proof: quick reviews can never authorize a broader pass.
    BroadRescanReview {
        space: String,
        expected: u64,
        proof: ContentDigest,
    },
    BroadRescanPending {
        proof: ContentDigest,
    },
    Rows {
        access: Access,
        rows: Vec<AssistantMemoryRow>,
        next: Option<(String, u16)>,
        /// Text of one opened entry, only for a copy to this phone.
        #[cfg(feature = "local-host")]
        text: Option<Zeroizing<String>>,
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
    /// One inspected conversation. Android names positions of `spaces`; the
    /// revision and all names come from the host's reply.
    Profile {
        access: Access,
        expected: u64,
        preset: AssistantMemoryPreset,
        automatic_recall: bool,
        scope: Scope,
        spaces: Vec<String>,
        read: Vec<String>,
        write: Option<String>,
        can_change: bool,
    },
    /// One page of rights and of releases to the chats on this device. Android
    /// names positions of rows, devices and releases.
    Grants {
        access: Access,
        rows: Vec<AssistantMemoryGrantRow>,
        devices: Vec<DeviceId>,
        next: Option<u16>,
        checked: Timestamp,
        releases: Vec<AssistantMemoryReleaseRow>,
        next_releases: Option<u16>,
        can_release: bool,
    },
    /// The approval with the exact offer and proof of the host's proposal.
    GrantReview(Box<Action>),
    /// Android names a position of a space. Its name, the current settings
    /// and their revision come from the host's reply.
    Settings {
        access: Access,
        rows: Vec<AssistantMemorySettingsRow>,
    },
    /// The change with the exact terms and proof of the host's preview.
    SettingsReview(Box<Settings>),
}

/// Where the next page of both lists of rights starts. None is at its end.
pub(super) struct RightsPage {
    rights: Option<u16>,
    releases: Option<u16>,
    /// What an earlier page said, for a page without releases of its own.
    can_release: bool,
}

/// Limits for a pin that never gives the conversation more than it uses now.
/// Only following the device's selection again lifts one.
fn narrowing(
    choice: Choice,
    scope: Scope,
    spaces: &[String],
    read: &[String],
    write: Option<String>,
) -> Result<Option<Narrowing>, Status> {
    match choice {
        Choice::FollowSelection if scope != Scope::FollowsDevice => Ok(None),
        Choice::NoMemory if scope != Scope::NoMemory => Ok(Some(Narrowing {
            read: Vec::new(),
            write: None,
        })),
        Choice::Only {
            read: chosen,
            write: keep,
        } => {
            let mut names = Vec::with_capacity(chosen.len().min(read.len()));
            for index in chosen {
                let name = spaces.get(index as usize).ok_or(Status::RefreshRequired)?;
                if !read.contains(name) || names.contains(name) {
                    return Err(Status::Denied);
                }
                names.push(name.clone());
            }
            let empty = names.is_empty() && !keep;
            let unchanged = names.len() == read.len() && keep == write.is_some();
            if empty || unchanged || (keep && write.is_none()) {
                return Err(Status::Denied);
            }
            Ok(Some(Narrowing {
                read: read
                    .iter()
                    .filter(|name| names.contains(name))
                    .cloned()
                    .collect(),
                write: write.filter(|_| keep),
            }))
        }
        Choice::FollowSelection | Choice::NoMemory => Err(Status::Denied),
    }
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

/// Exact terms of the use of one entry by one processor of this device.
fn propose_release(
    space: String,
    fact: String,
    expected: u64,
    processor: ReleaseProcessor,
) -> Result<Action, Status> {
    Ok(Action::Release {
        action: Release::Propose {
            offer: ReleaseOffer {
                space,
                fact,
                expected,
                processor: processor.try_into()?,
            },
        },
    })
}

fn rights_action(bound: Bound, command: Command) -> Result<Action, Status> {
    match (bound, command) {
        (
            Bound::Grants { rows, .. },
            Command::PreviewMemoryGrant {
                index,
                right: DeviceRight::DeviceInference,
                // Only this device knows the processors of its own chats.
                device: None,
                days: None,
                processor: Some(processor),
            },
        ) => {
            let row = rows
                .into_iter()
                .nth(index as usize)
                .ok_or(Status::RefreshRequired)?;
            let (Some(fact), Some(revision)) = (row.fact, row.revision) else {
                return Err(Status::Denied);
            };
            propose_release(row.space, fact, revision, processor)
        }
        (
            Bound::Grants {
                access, releases, ..
            },
            Command::WithdrawMemoryGrant {
                index,
                right: DeviceRight::DeviceInference,
            },
        ) if access.revoke => {
            // Also for an expired or ended one. Its own revision counts.
            let row = releases
                .into_iter()
                .nth(index as usize)
                .ok_or(Status::RefreshRequired)?;
            Ok(Action::Release {
                action: Release::Withdraw {
                    space: row.offer.space,
                    fact: row.offer.fact,
                    processor: row.offer.processor,
                    expected: row.revision,
                },
            })
        }
        (
            Bound::Grants {
                rows,
                devices,
                checked,
                ..
            },
            Command::PreviewMemoryGrant {
                index,
                right,
                device,
                days,
                processor: None,
            },
        ) => {
            let row = rows
                .into_iter()
                .nth(index as usize)
                .ok_or(Status::RefreshRequired)?;
            let right = wire_right(right).ok_or(Status::Denied)?;
            let device = device
                .map(|index| {
                    devices
                        .into_iter()
                        .nth(index as usize)
                        .ok_or(Status::RefreshRequired)
                })
                .transpose()?;
            // Another device can also get a right that this one has.
            let held = row
                .held
                .iter()
                .any(|held| held.right == right && held.state == AssistantMemoryGrantState::Active);
            if !row.available.contains(&right) && !(device.is_some() && held)
                || device.is_none() && days.is_some()
            {
                return Err(Status::Denied);
            }
            Ok(Action::Rights {
                action: Rights::Propose {
                    offer: Offer {
                        space: row.space,
                        fact: row.fact,
                        right,
                        device,
                        expires_at: grant_end(checked, days)?,
                    },
                },
            })
        }
        (Bound::Grants { access, rows, .. }, Command::WithdrawMemoryGrant { index, right })
            if access.revoke =>
        {
            // Also for an expired or ended right. Its own revision counts.
            let row = rows
                .into_iter()
                .nth(index as usize)
                .ok_or(Status::RefreshRequired)?;
            let right = wire_right(right).ok_or(Status::Denied)?;
            let held = row
                .held
                .iter()
                .find(|held| held.right == right)
                .ok_or(Status::RefreshRequired)?;
            Ok(Action::Rights {
                action: Rights::Withdraw {
                    expected: held.revision,
                    space: row.space,
                    fact: row.fact,
                    right,
                },
            })
        }
        (
            Bound::GrantReview(approval),
            Command::ConfirmMemoryGrant {
                acknowledged: agreed,
            },
        ) => {
            // The owner sees the consequence and agrees to it, or nothing
            // is sent.
            let shown = match approval.as_ref() {
                Action::Rights {
                    action: Rights::Approve { acknowledged, .. },
                }
                | Action::Release {
                    action: Release::Approve { acknowledged, .. },
                } => Some(*acknowledged),
                _ => None,
            };
            if shown != Some(agreed) {
                return Err(Status::Denied);
            }
            Ok(*approval)
        }
        _ => Err(Status::Denied),
    }
}

fn settings_action(bound: Bound, command: Command) -> Result<Settings, Status> {
    match (bound, command) {
        (Bound::Settings { .. } | Bound::SettingsReview(_), Command::MemorySettings) => {
            Ok(Settings::List)
        }
        (
            Bound::Settings { access, rows },
            Command::PreviewMemorySettings {
                space,
                learning,
                retain_days,
                review_days,
            },
        ) if access.settings => {
            let row = rows
                .into_iter()
                .nth(space as usize)
                .ok_or(Status::RefreshRequired)?;
            let settings = Rules {
                learning: learning.into(),
                retain_days,
                review_days,
            };
            // The host refuses each of these as well.
            if !settings.valid()
                || settings == row.settings
                || settings.shortens(&row.settings) && !access.forget
            {
                return Err(Status::Denied);
            }
            Ok(Settings::Preview {
                space: row.space,
                expected: row.revision,
                settings,
            })
        }
        (Bound::SettingsReview(change), Command::ConfirmMemorySettings) => Ok(*change),
        _ => Err(Status::Denied),
    }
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
    /// The rights open and continue with two lists, which are two requests.
    pub(super) fn rights_page(&self, command: &Command) -> Option<RightsPage> {
        match (self, command) {
            (Self::Sources { access, .. }, Command::MemoryGrants) if !access.share => None,
            (
                Self::Sources { .. } | Self::Grants { .. } | Self::GrantReview(_),
                Command::MemoryGrants,
            ) => Some(RightsPage {
                rights: Some(0),
                releases: Some(0),
                can_release: false,
            }),
            (
                Self::Grants {
                    next,
                    next_releases,
                    can_release,
                    ..
                },
                Command::Next,
            ) if next.is_some() || next_releases.is_some() => Some(RightsPage {
                rights: *next,
                releases: *next_releases,
                can_release: *can_release,
            }),
            _ => None,
        }
    }

    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (
                Self::Sources {
                    complete: true,
                    access,
                    revision,
                    sources,
                },
                Command::PreviewMemoryRescan,
            ) if access.save && access.share && access.rescan && revision > 0 => {
                let mut selected = sources.into_iter().filter(|source| source.selected_write);
                let target = selected.next().ok_or(Status::RefreshRequired)?;
                if selected.next().is_some()
                    || target.project
                    || target.shared
                    || !target.online
                    || !target.writable
                {
                    return Err(Status::Denied);
                }
                Ok(Action::PreviewRescan {
                    space: target.space,
                    expected: revision,
                })
            }
            (
                Self::RescanReview {
                    space,
                    expected,
                    proof,
                },
                Command::RescanMemory,
            ) => Ok(Action::Rescan {
                space,
                expected,
                proof,
            }),
            (Self::RescanPending { proof }, Command::MemoryRescanStatus) => {
                Ok(Action::RescanStatus { proof })
            }
            (
                Self::Sources {
                    complete: true,
                    access,
                    revision,
                    sources,
                },
                Command::PreviewBroadMemoryRescan,
            ) if access.save
                && access.share
                && access.rescan
                && access.broad_rescan
                && revision > 0 =>
            {
                let mut selected = sources.into_iter().filter(|source| source.selected_write);
                let target = selected.next().ok_or(Status::RefreshRequired)?;
                if selected.next().is_some()
                    || target.project
                    || target.shared
                    || !target.online
                    || !target.writable
                {
                    return Err(Status::Denied);
                }
                Ok(Action::PreviewBroadRescan {
                    space: target.space,
                    expected: revision,
                })
            }
            (
                Self::BroadRescanReview {
                    space,
                    expected,
                    proof,
                },
                Command::BroadRescanMemory,
            ) => Ok(Action::BroadRescan {
                space,
                expected,
                proof,
            }),
            (Self::BroadRescanPending { proof }, Command::BroadMemoryRescanStatus) => {
                Ok(Action::BroadRescanStatus { proof })
            }
            (Self::BroadRescanPending { proof }, Command::CancelBroadMemoryRescan) => {
                Ok(Action::CancelBroadRescan { proof })
            }
            (Self::Sources { .. }, Command::Search { query }) => {
                Ok(Action::Search { query, offset: 0 })
            }
            (
                Self::Sources {
                    access,
                    revision,
                    sources,
                    ..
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
                    // Also for an entry of a project, which has no other right.
                    Command::PreviewMemoryGrant {
                        index,
                        right: DeviceRight::DeviceInference,
                        device: None,
                        days: None,
                        processor: Some(processor),
                    } if access.share && access.view => {
                        let row = row(index)?;
                        propose_release(row.space, row.fact, row.revision, processor)
                    }
                    _ => Err(Status::Denied),
                }
            }
            (Self::Sources { access, .. }, Command::MemoryProfile) if access.share => {
                Ok(Action::Profile {
                    action: Profile::Inspect,
                })
            }
            (bound @ (Self::Grants { .. } | Self::GrantReview(_)), command) => {
                rights_action(bound, command)
            }
            (Self::Sources { access, .. }, Command::MemorySettings) if access.settings => {
                Ok(Action::Settings {
                    action: Settings::List,
                })
            }
            (bound @ (Self::Settings { .. } | Self::SettingsReview(_)), command) => {
                settings_action(bound, command).map(|action| Action::Settings { action })
            }
            (Self::Profile { .. }, Command::MemoryProfile) => Ok(Action::Profile {
                action: Profile::Inspect,
            }),
            (
                Self::Profile {
                    access,
                    expected,
                    preset,
                    automatic_recall,
                    scope,
                    spaces,
                    read,
                    write,
                    can_change: true,
                },
                Command::SelectMemoryProfile { choice },
            ) if access.select => {
                let narrowed = narrowing(choice, scope, &spaces, &read, write)?;
                Ok(Action::Profile {
                    action: Profile::Select {
                        expected,
                        preset,
                        automatic_recall,
                        narrowed,
                    },
                })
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

    /// The one entry the owner opened, with its text. The page stays usable.
    /// An entry of a project never becomes a memory of this phone.
    #[cfg(feature = "local-host")]
    fn opened(&self, now: Instant) -> Option<(&AssistantMemoryRow, &str)> {
        let Binding::Memory(Bound::Rows {
            access,
            rows,
            text: Some(text),
            ..
        }) = &self.state
        else {
            return None;
        };
        match rows.as_slice() {
            [row] if now < self.until && access.view && !row.project => Some((row, text.as_str())),
            _ => None,
        }
    }
}

#[cfg(feature = "local-host")]
#[uniffi::export]
impl MobilePersonalUiaOwnerReview {
    /// Stores a separate copy of the opened entry on this phone. The server is
    /// not contacted, and the page stays usable and is not renewed. Blocks;
    /// call it off the main thread.
    pub fn keep_on_device(
        &self,
        store: Arc<DeviceMemoryStore>,
        space: MobileDeviceMemorySpace,
        mutation_id: String,
    ) -> Result<MobileDeviceMemoryRow, MobileDeviceMemoryError> {
        let ended = MobileDeviceMemoryError::NotReviewed;
        if !self.reader.upgrade().is_some_and(|reader| reader.current()) {
            return Err(ended);
        }
        // Released before the store writes.
        let (origin, text) = {
            let page = self.page.lock().map_err(|_| ended)?;
            let (row, text) = page
                .as_ref()
                .and_then(|authority| authority.opened(Instant::now()))
                .ok_or(ended)?;
            let origin = MobileDeviceMemoryOrigin {
                space: row.space.clone(),
                fact: row.fact.clone(),
                revision: row.revision,
            };
            (origin, Zeroizing::new(text.to_owned()))
        };
        store.keep_copy(space, &text, origin, &mutation_id)
    }
}

/// The use in chats on this device has its own requests.
fn wire_right(right: DeviceRight) -> Option<WireDeviceRight> {
    match right {
        DeviceRight::Read => Some(WireDeviceRight::Read),
        DeviceRight::Inference => Some(WireDeviceRight::Inference),
        DeviceRight::Outreach => Some(WireDeviceRight::Outreach),
        DeviceRight::Write => Some(WireDeviceRight::Write),
        DeviceRight::DeviceInference => None,
    }
}

impl TryFrom<ReleaseProcessor> for WireProcessor {
    type Error = Status;

    fn try_from(processor: ReleaseProcessor) -> Result<Self, Status> {
        let processor = match processor {
            ReleaseProcessor::OnDevice => Self::OnDevice,
            ReleaseProcessor::Remote {
                provider,
                model,
                origin,
                binding,
            } => Self::Remote {
                provider,
                model,
                origin,
                binding: binding.parse().map_err(|_| Status::Denied)?,
            },
        };
        processor.valid().then_some(processor).ok_or(Status::Denied)
    }
}

impl From<WireProcessor> for ReleaseProcessor {
    fn from(processor: WireProcessor) -> Self {
        match processor {
            WireProcessor::OnDevice => Self::OnDevice,
            WireProcessor::Remote {
                provider,
                model,
                origin,
                binding,
            } => Self::Remote {
                provider,
                model,
                origin,
                binding: binding.to_string(),
            },
        }
    }
}

impl From<&AssistantMemoryReleaseRow> for MobileMemoryReleaseRow {
    fn from(row: &AssistantMemoryReleaseRow) -> Self {
        Self {
            space: row.offer.space.clone(),
            fact: row.offer.fact.clone(),
            entry_revision: row.offer.expected,
            project: row.project,
            processor: row.offer.processor.clone().into(),
            revision: row.revision,
            expires_at: row.expires_at.map(|end| end.to_string()),
            state: row.state.into(),
        }
    }
}

impl From<WireDeviceRight> for DeviceRight {
    fn from(right: WireDeviceRight) -> Self {
        match right {
            WireDeviceRight::Read => Self::Read,
            WireDeviceRight::Inference => Self::Inference,
            WireDeviceRight::Outreach => Self::Outreach,
            WireDeviceRight::Write => Self::Write,
        }
    }
}

impl From<MobileMemoryLearning> for AssistantMemoryLearning {
    fn from(learning: MobileMemoryLearning) -> Self {
        match learning {
            MobileMemoryLearning::Off => Self::Off,
            MobileMemoryLearning::Manual => Self::Manual,
            MobileMemoryLearning::ApprovedAutomatic => Self::ApprovedAutomatic,
        }
    }
}

impl From<AssistantMemoryLearning> for MobileMemoryLearning {
    fn from(learning: AssistantMemoryLearning) -> Self {
        match learning {
            AssistantMemoryLearning::Off => Self::Off,
            AssistantMemoryLearning::Manual => Self::Manual,
            AssistantMemoryLearning::ApprovedAutomatic => Self::ApprovedAutomatic,
        }
    }
}

impl From<&AssistantMemorySettingsRow> for MobileMemorySettingsRow {
    fn from(row: &AssistantMemorySettingsRow) -> Self {
        Self {
            space: row.space.clone(),
            shared: row.shared,
            learning: row.settings.learning.into(),
            retain_days: row.settings.retain_days,
            review_days: row.settings.review_days,
            revision: row.revision,
            review_due: row.review_due,
            review: row.review.clone(),
        }
    }
}

impl From<AssistantMemoryGrantState> for MobileMemoryGrantState {
    fn from(state: AssistantMemoryGrantState) -> Self {
        match state {
            AssistantMemoryGrantState::Active => Self::Active,
            AssistantMemoryGrantState::Expired => Self::Expired,
            AssistantMemoryGrantState::Ended => Self::Ended,
            AssistantMemoryGrantState::ModelChanged => Self::ModelChanged,
        }
    }
}

impl From<&AssistantMemoryHeldRight> for MobileMemoryHeldRight {
    fn from(row: &AssistantMemoryHeldRight) -> Self {
        Self {
            right: row.right.into(),
            state: row.state.into(),
            revision: row.revision,
            expires_at: row.expires_at.map(|end| end.to_string()),
            provider: row.provider.clone(),
            model: row.model.clone(),
        }
    }
}

impl From<&AssistantMemoryGrantRow> for MobileMemoryGrantRow {
    fn from(row: &AssistantMemoryGrantRow) -> Self {
        Self {
            space: row.space.clone(),
            fact: row.fact.clone(),
            revision: row.revision,
            selected: row.selected,
            held: row.held.iter().map(Into::into).collect(),
            available: row.available.iter().copied().map(Into::into).collect(),
            renew: row.renew.iter().copied().map(Into::into).collect(),
        }
    }
}

fn shown_proposal(row: AssistantMemoryGrantProposal) -> Option<MobileMemoryGrantProposal> {
    Some(MobileMemoryGrantProposal {
        space: row.offer.space,
        fact: row.offer.fact,
        right: row.offer.right.into(),
        device: row.offer.device?.as_str().to_owned(),
        expires_at: row.offer.expires_at.map(|end| end.to_string()),
        valid_until: row.valid_until.to_string(),
    })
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

impl From<AssistantMemoryPreset> for MobileMemoryPreset {
    fn from(preset: AssistantMemoryPreset) -> Self {
        match preset {
            AssistantMemoryPreset::CloudPersonal => Self::CloudPersonal,
            AssistantMemoryPreset::LocalShared => Self::LocalShared,
            AssistantMemoryPreset::LocalIndependent => Self::LocalIndependent,
            AssistantMemoryPreset::StrictOffline => Self::StrictOffline,
            AssistantMemoryPreset::Temporary => Self::Temporary,
        }
    }
}

impl From<AssistantMemorySourceKind> for MobileMemorySourceKind {
    fn from(kind: AssistantMemorySourceKind) -> Self {
        match kind {
            AssistantMemorySourceKind::Personal => Self::Personal,
            AssistantMemorySourceKind::Shared => Self::Shared,
            AssistantMemorySourceKind::Project => Self::Project,
        }
    }
}

impl From<AssistantMemorySourceResidence> for MobileMemorySourceResidence {
    fn from(residence: AssistantMemorySourceResidence) -> Self {
        match residence {
            AssistantMemorySourceResidence::Host => Self::Host,
            AssistantMemorySourceResidence::Device => Self::Device,
            AssistantMemorySourceResidence::Remote => Self::Remote,
        }
    }
}

impl From<AssistantTranscriptResidence> for MobileMemoryTranscriptResidence {
    fn from(residence: AssistantTranscriptResidence) -> Self {
        match residence {
            AssistantTranscriptResidence::Host => Self::Host,
            AssistantTranscriptResidence::Device => Self::Device,
            AssistantTranscriptResidence::Transient => Self::Transient,
        }
    }
}

impl From<AssistantMemoryDisclosure> for MobileMemoryDisclosure {
    fn from(disclosure: AssistantMemoryDisclosure) -> Self {
        match disclosure {
            AssistantMemoryDisclosure::None => Self::None,
            AssistantMemoryDisclosure::PerApproval => Self::PerApproval,
        }
    }
}

impl From<AssistantMemoryRetention> for MobileMemoryRetention {
    fn from(retention: AssistantMemoryRetention) -> Self {
        match retention {
            AssistantMemoryRetention::Unknown => Self::Unknown,
            AssistantMemoryRetention::UntilDeleted => Self::UntilDeleted,
            AssistantMemoryRetention::Days { days } => Self::Days { days },
        }
    }
}

impl From<AssistantMemoryProcessor> for MobileMemoryProcessor {
    fn from(row: AssistantMemoryProcessor) -> Self {
        Self {
            provider: row.provider,
            model: row.model,
            remote: row.remote,
        }
    }
}

fn project_profile(
    profile: AssistantMemoryProfileView,
    access: Access,
    partial: bool,
) -> (View, Bound) {
    // The host hides names this device may not see. An empty limit in a
    // partial reply therefore does not prove that nothing is used.
    let scope = match &profile.narrowed {
        None => Scope::FollowsDevice,
        Some(limit) if limit.read.is_empty() && limit.write.is_none() && !partial => {
            Scope::NoMemory
        }
        Some(_) => Scope::Narrowed,
    };
    let can_change = profile.can_change && access.select;
    let bound = Bound::Profile {
        access,
        expected: profile.revision,
        preset: profile.preset,
        automatic_recall: profile.automatic_recall,
        scope,
        spaces: profile
            .sources
            .iter()
            .map(|row| row.space.clone())
            .collect(),
        read: profile.read.clone(),
        write: profile.write.clone(),
        can_change,
    };
    let sources = profile
        .sources
        .into_iter()
        .map(|row| MobileMemoryProfileSource {
            read: profile.read.contains(&row.space),
            write: profile.write.as_ref() == Some(&row.space),
            space: row.space,
            kind: row.kind.into(),
            residence: row.residence.into(),
            online: row.online,
            writable: row.writable,
            locked: row.locked,
            verified_at: row.verified_at.map(|time| time.to_string()),
        })
        .collect();
    let view = View::MemoryProfile {
        access,
        profile: Box::new(MobileMemoryProfile {
            partial,
            can_change,
            revision: profile.revision,
            selection_revision: profile.selection_revision,
            pinned: profile.pinned,
            scope,
            preset: profile.preset.into(),
            automatic_recall: profile.automatic_recall,
            automatic_recall_available: profile.automatic_recall_available,
            sources,
            runtime_node: profile.runtime_node,
            processor: profile.processor.map(Into::into),
            transcript: profile.transcript.residence.into(),
            transcript_synced: profile.transcript.synced,
            disclosure: profile.disclosure.into(),
            retention: profile.retention.into(),
            capture: profile.capture,
        }),
    };
    (view, bound)
}

fn project_rights(result: RightsOutcome, access: Access, checked: Timestamp) -> (View, Bound) {
    match result {
        RightsOutcome::List {
            can_grant,
            rows,
            next_offset,
            devices,
            proposals,
        } => {
            let view = View::MemoryGrants {
                access,
                can_grant,
                rows: rows.iter().map(Into::into).collect(),
                devices: devices
                    .iter()
                    .map(|device| device.as_str().to_owned())
                    .collect(),
                proposals: proposals.into_iter().filter_map(shown_proposal).collect(),
                more: next_offset.is_some(),
                releases: None,
            };
            let next = Bound::Grants {
                access,
                rows,
                devices,
                next: next_offset,
                checked,
                releases: Vec::new(),
                next_releases: None,
                can_release: false,
            };
            (view, next)
        }
        RightsOutcome::Proposal {
            offer,
            shared,
            provider,
            model,
            expires_at,
            replaces,
            proof,
            ..
        } => {
            let view = View::MemoryGrantPreview {
                space: offer.space.clone(),
                fact: offer.fact.clone(),
                right: offer.right.into(),
                device: offer
                    .device
                    .as_ref()
                    .map(|device| device.as_str().to_owned()),
                expires_at: expires_at.map(|end| end.to_string()),
                provider,
                model,
                shared,
                replaces,
                processor: None,
            };
            let next = Bound::GrantReview(Box::new(Action::Rights {
                action: Rights::Approve {
                    acknowledged: offer.right.discloses(),
                    offer,
                    proof,
                },
            }));
            (view, next)
        }
    }
}

fn project_releases(
    result: Releases,
    access: Access,
    checked: Timestamp,
) -> Result<(View, Bound), Status> {
    match result {
        Releases::List {
            can_release,
            rows,
            next_offset,
        } => {
            let view = View::MemoryGrants {
                access,
                can_grant: can_release,
                rows: Vec::new(),
                devices: Vec::new(),
                proposals: Vec::new(),
                more: next_offset.is_some(),
                releases: Some(MobileMemoryReleases {
                    loaded: true,
                    can_release,
                    rows: rows.iter().map(Into::into).collect(),
                    continued: false,
                }),
            };
            let next = Bound::Grants {
                access,
                rows: Vec::new(),
                devices: Vec::new(),
                next: None,
                checked,
                releases: rows,
                next_releases: next_offset,
                can_release,
            };
            Ok((view, next))
        }
        Releases::Proposal {
            offer,
            shared,
            expires_at,
            replaces,
            proof,
            ..
        } => {
            let view = View::MemoryGrantPreview {
                space: offer.space.clone(),
                fact: Some(offer.fact.clone()),
                right: DeviceRight::DeviceInference,
                device: None,
                expires_at: expires_at.map(|end| end.to_string()),
                provider: None,
                model: None,
                shared,
                replaces,
                processor: Some(offer.processor.clone().into()),
            };
            let next = Bound::GrantReview(Box::new(Action::Release {
                action: Release::Approve {
                    acknowledged: offer.processor.leaves_device(),
                    offer,
                    proof,
                },
            }));
            Ok((view, next))
        }
        // An owner page never asks for the text and never shows it.
        Releases::Released { .. } => Err(Status::Unavailable),
    }
}

/// Adds the first or next releases to a page of the other rights.
fn with_releases(mut page: Projection, releases: Result<Projection, Status>) -> Projection {
    if let (
        View::MemoryGrants {
            releases: shown,
            more,
            ..
        },
        Some(Binding::Memory(Bound::Grants {
            releases: bound,
            next_releases,
            can_release,
            ..
        })),
    ) = (&mut page.result, &mut page.next)
    {
        match releases {
            Ok(Projection {
                lifetime,
                result:
                    View::MemoryGrants {
                        releases: Some(found),
                        more: follows,
                        ..
                    },
                next:
                    Some(Binding::Memory(Bound::Grants {
                        releases: rows,
                        next_releases: next,
                        ..
                    })),
                ..
            }) => {
                *can_release = found.can_release;
                *shown = Some(found);
                *more |= follows;
                *bound = rows;
                *next_releases = next;
                page.lifetime = page.lifetime.min(lifetime);
            }
            // The server does not have this function.
            Err(Status::Denied) => {}
            _ => {
                *shown = Some(MobileMemoryReleases {
                    loaded: false,
                    can_release: false,
                    rows: Vec::new(),
                    continued: false,
                });
            }
        }
    }
    page
}

/// A further page after the last release. The owner can still approve one.
fn without_more_releases(mut page: Projection, allowed: bool) -> Projection {
    if let (
        View::MemoryGrants { releases, .. },
        Some(Binding::Memory(Bound::Grants { can_release, .. })),
    ) = (&mut page.result, &mut page.next)
        && allowed
    {
        *releases = Some(MobileMemoryReleases {
            loaded: true,
            can_release: true,
            rows: Vec::new(),
            continued: true,
        });
        *can_release = true;
    }
    page
}

impl MobilePersonalUiaVisit {
    async fn rights_list(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        until: Option<Instant>,
        action: Action,
    ) -> Result<Projection, Status> {
        let request = AssistantMemoryRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let (reply, known) = self.exchange_memory(request, (false, until)).await?;
        project(reply, None, known)
    }

    /// The releases are an extension of their own. Their failure never hides
    /// the other rights.
    pub(super) async fn memory_rights(
        &self,
        page: RightsPage,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        until: Option<Instant>,
    ) -> Result<Projection, Status> {
        let releases = |offset| Action::Release {
            action: Release::List { offset },
        };
        let Some(offset) = page.rights else {
            let offset = page.releases.ok_or(Status::RefreshRequired)?;
            return self
                .rights_list(grant_revision, sharing_revision, until, releases(offset))
                .await;
        };
        let action = Action::Rights {
            action: Rights::List { offset },
        };
        let rights = self
            .rights_list(grant_revision, sharing_revision, until, action)
            .await?;
        let Some(offset) = page.releases else {
            return Ok(without_more_releases(rights, page.can_release));
        };
        let found = self
            .rights_list(rights.grant, rights.sharing, until, releases(offset))
            .await;
        Ok(with_releases(rights, found))
    }
}

fn project_settings(result: SettingsOutcome, access: Access) -> (View, Bound) {
    match result {
        SettingsOutcome::List { rows } => {
            let view = View::MemorySettings {
                access,
                rows: rows.iter().map(Into::into).collect(),
            };
            (view, Bound::Settings { access, rows })
        }
        SettingsOutcome::Preview {
            space,
            settings,
            revision,
            removes,
            proof,
        } => {
            let view = View::MemorySettingsPreview {
                space: space.clone(),
                learning: settings.learning.into(),
                retain_days: settings.retain_days,
                review_days: settings.review_days,
                revision,
                removes,
            };
            let next = Bound::SettingsReview(Box::new(Settings::Configure {
                space,
                expected: revision,
                settings,
                proof,
            }));
            (view, next)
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

/// `known` is what this exact visit negotiated. It is never inferred from another right or a failed request.
pub(super) fn project(
    reply: AssistantMemoryReply,
    query: Option<String>,
    known: Extensions,
) -> Result<Projection, Status> {
    let share = known.spaces;
    let mut access = Access {
        view: reply.access.view,
        save: reply.access.save,
        forget: reply.access.forget,
        select: reply.access.select,
        revoke: reply.access.revoke,
        share,
        release: known.release,
        rescan: known.rescan && share,
        broad_rescan: known.broad_rescan && known.rescan && share,
        // Before `select` is narrowed to what this overview can replace.
        settings: share && reply.access.select,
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
                complete: !reply.partial,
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
                #[cfg(feature = "local-host")]
                text: None,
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
                #[cfg(feature = "local-host")]
                text: Some(Zeroizing::new(text.clone())),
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
        Outcome::RescanPreview {
            space,
            expected,
            provider,
            model,
            origin,
            proof,
        } if known.rescan && share && !reply.partial => (
            View::MemoryRescanPreview {
                space: space.clone(),
                provider,
                model,
                origin,
            },
            Some(Binding::Memory(Bound::RescanReview {
                space,
                expected,
                proof,
            })),
        ),
        Outcome::RescanPending { proof } if known.rescan && share && !reply.partial => (
            View::MemoryRescanPending,
            Some(Binding::Memory(Bound::RescanPending { proof })),
        ),
        Outcome::Rescanned {
            scanned,
            skipped,
            added,
            existing,
            limited,
        } if known.rescan && share && !reply.partial => (
            View::MemoryRescanned {
                scanned,
                skipped,
                added,
                existing,
                limited,
            },
            None,
        ),
        Outcome::BroadRescanPreview {
            space,
            expected,
            provider,
            model,
            origin,
            proof,
        } if access.broad_rescan && !reply.partial => (
            View::BroadMemoryRescanPreview {
                space: space.clone(),
                provider,
                model,
                origin,
            },
            Some(Binding::Memory(Bound::BroadRescanReview {
                space,
                expected,
                proof,
            })),
        ),
        Outcome::BroadRescanPending {
            proof,
            completed,
            pages,
        } if access.broad_rescan && !reply.partial && completed <= pages && pages <= 4 => (
            View::BroadMemoryRescanPending { completed, pages },
            Some(Binding::Memory(Bound::BroadRescanPending { proof })),
        ),
        Outcome::BroadRescanned {
            scanned,
            skipped,
            added,
            existing,
            limited,
            completed,
            pages,
            cancelled,
        } if access.broad_rescan
            && !reply.partial
            && completed <= pages
            && pages <= 4
            && if cancelled {
                added == 0 && existing == 0
            } else {
                completed == pages
            } =>
        {
            (
                View::BroadMemoryRescanned {
                    scanned,
                    skipped,
                    added,
                    existing,
                    limited,
                    completed,
                    pages,
                    cancelled,
                },
                None,
            )
        }
        Outcome::Changed { revision, replay } => (View::Applied { revision, replay }, None),
        Outcome::Conflict { current_revision } => (View::Conflict { current_revision }, None),
        Outcome::Shared { result } if share => {
            let (view, next) = project_shared(result, reply.checked_at)?;
            (view, Some(Binding::Memory(next)))
        }
        Outcome::Profile { profile } if share => {
            let (view, next) = project_profile(*profile, access, reply.partial);
            (view, Some(Binding::Memory(next)))
        }
        Outcome::Rights { result } if share => {
            let (view, next) = project_rights(*result, access, reply.checked_at);
            (view, Some(Binding::Memory(next)))
        }
        Outcome::Settings { result } if share => {
            let (view, next) = project_settings(*result, access);
            (view, Some(Binding::Memory(next)))
        }
        Outcome::Release { result } if known.release => {
            let (view, next) = project_releases(*result, access, reply.checked_at)?;
            (view, Some(Binding::Memory(next)))
        }
        Outcome::BroadRescanPreview { .. }
        | Outcome::BroadRescanPending { .. }
        | Outcome::BroadRescanned { .. }
        | Outcome::RescanPreview { .. }
        | Outcome::RescanPending { .. }
        | Outcome::Rescanned { .. }
        | Outcome::Shared { .. }
        | Outcome::Profile { .. }
        | Outcome::Rights { .. }
        | Outcome::Settings { .. }
        | Outcome::Release { .. }
        | Outcome::Candidates { .. } => {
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

    fn known(all: bool) -> Extensions {
        Extensions {
            spaces: all,
            release: all,
            rescan: all,
            broad_rescan: all,
        }
    }

    fn metadata() -> Bound {
        Bound::Rows {
            access: Access {
                view: false,
                save: false,
                forget: true,
                select: false,
                revoke: true,
                share: false,
                release: false,
                rescan: false,
                broad_rescan: false,
                settings: false,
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
            #[cfg(feature = "local-host")]
            text: None,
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

    /// The page of one opened entry, as `change` leaves it.
    #[cfg(feature = "local-host")]
    fn opened_page(
        until: Instant,
        change: impl FnOnce(&mut Access, &mut Vec<AssistantMemoryRow>),
    ) -> Authority {
        let mut page = page(until, |_| {});
        if let Binding::Memory(Bound::Rows {
            access, rows, text, ..
        }) = &mut page.state
        {
            rows.truncate(1);
            *text = Some(Zeroizing::new("Oat milk".into()));
            change(access, rows);
        }
        page
    }

    #[cfg(feature = "local-host")]
    #[test]
    fn only_an_opened_own_entry_of_a_current_page_can_be_copied() {
        let now = Instant::now();
        let until = now + Duration::from_secs(5);
        let page = opened_page(until, |_, _| {});
        assert!(page.opened(now).is_some_and(|(row, text)| {
            row.space == "shared" && row.fact == "food" && row.revision == 4 && text == "Oat milk"
        }));
        assert!(page.opened(until).is_none());
        assert!(matches!(
            page.resolve(Command::Get { index: 0 }, now),
            Ok(super::super::Action::Memory(Action::Get { fact, .. })) if fact == "food"
        ));

        let refused = [
            opened_page(until, |_, rows| rows.push(rows[0].clone())),
            opened_page(until, |_, rows| rows.clear()),
            opened_page(until, |_, rows| rows[0].project = true),
            opened_page(until, |access, _| access.view = false),
        ];
        assert!(refused.iter().all(|page| page.opened(now).is_none()));
        let mut hidden = opened_page(until, |_, _| {});
        if let Binding::Memory(Bound::Rows { text, .. }) = &mut hidden.state {
            *text = None;
        }
        assert!(hidden.opened(now).is_none());
        let mut overview = opened_page(until, |_, _| {});
        overview.state = Binding::Memory(sources(false));
        assert!(overview.opened(now).is_none());
    }

    #[test]
    fn a_copy_to_the_server_saves_the_exact_revision_only() {
        let create = |change: fn(&mut Source)| {
            let mut bound = sources(false);
            if let Bound::Sources { sources, .. } = &mut bound {
                let mut source = Source {
                    space: "home".into(),
                    project: false,
                    shared: false,
                    online: true,
                    writable: true,
                    read_position: None,
                    selected_write: true,
                };
                change(&mut source);
                sources.push(source);
            }
            bound.action(Command::Create {
                source: 0,
                fact: "milk".into(),
                text: "Oat milk".into(),
            })
        };
        assert!(matches!(
            create(|_| {}),
            Ok(Action::Save { space, fact, expected: 0, text })
                if space == "home" && fact == "milk" && text == "Oat milk"
        ));
        let changes: [fn(&mut Source); 3] = [
            |source| source.selected_write = false,
            |source| source.writable = false,
            |source| source.project = true,
        ];
        for change in changes {
            assert!(matches!(create(change), Err(Status::Denied)));
        }

        let replace = |can_save: bool| {
            let mut bound = metadata();
            if let Bound::Rows { access, rows, .. } = &mut bound {
                access.save = true;
                rows[0].can_save = can_save;
            }
            bound.action(Command::Update {
                index: 0,
                text: "Oat milk".into(),
            })
        };
        assert!(matches!(
            replace(true),
            Ok(Action::Save { space, fact, expected: 4, text })
                if space == "shared" && fact == "food" && text == "Oat milk"
        ));
        assert!(matches!(replace(false), Err(Status::Denied)));
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn sources(share: bool) -> Bound {
        Bound::Sources {
            complete: true,
            access: Access {
                view: true,
                save: true,
                forget: true,
                select: true,
                revoke: true,
                share,
                release: share,
                rescan: share,
                broad_rescan: share,
                settings: share,
            },
            revision: 1,
            sources: vec![],
        }
    }

    fn rescan_overview() -> Bound {
        let mut bound = sources(true);
        if let Bound::Sources {
            revision, sources, ..
        } = &mut bound
        {
            *revision = 7;
            sources.push(Source {
                space: "host-selected".into(),
                project: false,
                shared: false,
                online: true,
                writable: true,
                read_position: None,
                selected_write: true,
            });
        }
        bound
    }

    #[test]
    fn rescan_uses_only_the_host_selected_personal_write_space_and_revision() {
        assert!(matches!(
            rescan_overview().action(Command::PreviewMemoryRescan),
            Ok(Action::PreviewRescan { space, expected: 7 }) if space == "host-selected"
        ));
        let changes: [fn(&mut Source); 5] = [
            |source| source.selected_write = false,
            |source| source.writable = false,
            |source| source.online = false,
            |source| source.shared = true,
            |source| source.project = true,
        ];
        for change in changes {
            let mut bound = rescan_overview();
            if let Bound::Sources { sources, .. } = &mut bound {
                change(&mut sources[0]);
            }
            assert!(bound.action(Command::PreviewMemoryRescan).is_err());
        }
        for (save, share, revision) in [(false, true, 7), (true, false, 7), (true, true, 0)] {
            let mut bound = rescan_overview();
            if let Bound::Sources {
                access,
                revision: expected,
                ..
            } = &mut bound
            {
                access.save = save;
                access.share = share;
                *expected = revision;
            }
            assert!(bound.action(Command::PreviewMemoryRescan).is_err());
        }
        let mut duplicate = rescan_overview();
        if let Bound::Sources { sources, .. } = &mut duplicate {
            sources.push(sources[0].clone());
        }
        assert!(duplicate.action(Command::PreviewMemoryRescan).is_err());
        assert!(sources(true).action(Command::PreviewMemoryRescan).is_err());
        assert!(metadata().action(Command::PreviewMemoryRescan).is_err());
        assert!(
            inspected(|_| {})
                .1
                .action(Command::PreviewMemoryRescan)
                .is_err()
        );
    }

    #[test]
    fn rescan_start_and_status_require_their_exact_preceding_host_page() {
        let proof = ContentDigest::of(b"host-bound-rescan-preview");
        let preview = || Bound::RescanReview {
            space: "host-selected".into(),
            expected: 7,
            proof,
        };
        let start = preview().action(Command::RescanMemory);
        assert!(
            matches!(start, Ok(Action::Rescan { space, expected: 7, proof: held })
            if space == "host-selected" && held == proof)
        );
        assert!(preview().action(Command::MemoryRescanStatus).is_err());
        assert!(preview().action(Command::PreviewMemoryRescan).is_err());
        let pending = || Bound::RescanPending { proof };
        assert!(matches!(pending().action(Command::MemoryRescanStatus),
            Ok(Action::RescanStatus { proof: held }) if held == proof));
        assert!(pending().action(Command::RescanMemory).is_err());
        assert!(pending().action(Command::PreviewMemoryRescan).is_err());
        assert!(rescan_overview().action(Command::RescanMemory).is_err());
        assert!(
            rescan_overview()
                .action(Command::MemoryRescanStatus)
                .is_err()
        );
        let mut partial = rescan_overview();
        if let Bound::Sources { complete, .. } = &mut partial {
            *complete = false;
        }
        assert!(partial.action(Command::PreviewMemoryRescan).is_err());
    }

    #[test]
    fn rescan_requires_a_fresh_overview_with_bound_sharing_authority() {
        let now = Instant::now();
        let page = |sharing, until| Authority {
            grant: NonZeroU64::MIN,
            sharing,
            until,
            state: Binding::Memory(rescan_overview()),
        };
        assert!(matches!(
            page(Some(NonZeroU64::MIN), now + Duration::from_secs(5))
                .resolve(Command::PreviewMemoryRescan, now),
            Ok(super::super::Action::Memory(Action::PreviewRescan {
                expected: 7,
                ..
            }))
        ));
        assert!(matches!(
            page(None, now + Duration::from_secs(5)).resolve(Command::PreviewMemoryRescan, now),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            page(Some(NonZeroU64::MIN), now).resolve(Command::PreviewMemoryRescan, now),
            Err(Status::RefreshRequired)
        ));
    }

    fn rescan_reply(
        result: Outcome,
        partial: bool,
    ) -> Result<AssistantMemoryReply, serde_json::Error> {
        let now = Timestamp::UNIX_EPOCH;
        serde_json::from_value(serde_json::json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "host", "issuer_key_fingerprint": vec![1; 32],
                        "tenant": "home", "user_id": "owner",
                    },
                    "instance_id": "research",
                },
                "coordinator": {
                    "node": "host", "key_fingerprint": vec![2; 32], "epoch": 1,
                },
            },
            "definition": {
                "id": "research", "revision": 1,
                "digest": ContentDigest::of(b"definition"),
            },
            "config_revision": 1, "grant_revision": 1, "sharing_revision": 1,
            "checked_at": now, "expires_at": now + SignedDuration::from_secs(60),
            "access": {
                "view": true, "save": true, "forget": true, "select": true, "revoke": true,
            },
            "writable": true, "partial": partial, "result": result,
        }))
    }

    #[test]
    fn rescan_projection_preserves_the_host_preview_pending_proof_and_counts() -> TestResult {
        let proof = ContentDigest::of(b"preview");
        let preview = || Outcome::RescanPreview {
            space: "host-selected".into(),
            expected: 7,
            provider: "selected-provider".into(),
            model: "selected-model".into(),
            origin: Some("https://selected-origin.example".into()),
            proof,
        };
        let shown = project(rescan_reply(preview(), false)?, None, known(true))
            .map_err(|_| "preview refused")?;
        assert!(matches!(shown.result,
            View::MemoryRescanPreview { space, provider, model, origin }
                if space == "host-selected" && provider == "selected-provider"
                    && model == "selected-model"
                    && origin.as_deref() == Some("https://selected-origin.example")));
        assert!(matches!(shown.next,
            Some(Binding::Memory(Bound::RescanReview { expected: 7, proof: held, .. })) if held == proof));
        let pending = project(
            rescan_reply(Outcome::RescanPending { proof }, false)?,
            None,
            known(true),
        )
        .map_err(|_| "pending refused")?;
        assert!(matches!(pending.result, View::MemoryRescanPending));
        assert!(matches!(pending.next,
            Some(Binding::Memory(Bound::RescanPending { proof: held })) if held == proof));
        let result = || Outcome::Rescanned {
            scanned: 8,
            skipped: 2,
            added: 3,
            existing: 3,
            limited: true,
        };
        let complete = project(rescan_reply(result(), false)?, None, known(true))
            .map_err(|_| "completed rescan refused")?;
        assert!(matches!(
            complete.result,
            View::MemoryRescanned {
                scanned: 8,
                skipped: 2,
                added: 3,
                existing: 3,
                limited: true
            }
        ));
        assert!(complete.next.is_none());
        for (partial, negotiated) in [(true, true), (false, false)] {
            for outcome in [preview(), Outcome::RescanPending { proof }, result()] {
                assert!(matches!(
                    project(rescan_reply(outcome, partial)?, None, known(negotiated)),
                    Err(Status::Unavailable)
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn rescan_confirmation_and_status_cannot_outlive_their_authority() {
        let now = Instant::now();
        let proof = ContentDigest::of(b"preview");
        for (sharing, until) in [
            (None, now + Duration::from_secs(5)),
            (Some(NonZeroU64::MIN), now),
        ] {
            for confirm in [false, true] {
                let authority = Authority {
                    grant: NonZeroU64::MIN,
                    sharing,
                    until,
                    state: Binding::Memory(if confirm {
                        Bound::RescanReview {
                            space: "host-selected".into(),
                            expected: 7,
                            proof,
                        }
                    } else {
                        Bound::RescanPending { proof }
                    }),
                };
                let command = if confirm {
                    Command::RescanMemory
                } else {
                    Command::MemoryRescanStatus
                };
                assert!(matches!(
                    authority.resolve(command, now),
                    Err(Status::RefreshRequired)
                ));
            }
        }
    }

    #[test]
    fn broad_preview_requires_its_own_feature_and_the_same_exact_personal_target() {
        assert!(
            matches!(rescan_overview().action(Command::PreviewBroadMemoryRescan),
            Ok(Action::PreviewBroadRescan { space, expected: 7 }) if space == "host-selected")
        );
        let changes: [fn(&mut Source); 5] = [
            |source| source.selected_write = false,
            |source| source.writable = false,
            |source| source.online = false,
            |source| source.shared = true,
            |source| source.project = true,
        ];
        for change in changes {
            let mut bound = rescan_overview();
            if let Bound::Sources { sources, .. } = &mut bound {
                change(&mut sources[0]);
            }
            assert!(bound.action(Command::PreviewBroadMemoryRescan).is_err());
        }
        let changes: [fn(&mut Bound); 7] = [
            |bound| {
                if let Bound::Sources { access, .. } = bound {
                    access.save = false;
                }
            },
            |bound| {
                if let Bound::Sources { access, .. } = bound {
                    access.share = false;
                }
            },
            |bound| {
                if let Bound::Sources { access, .. } = bound {
                    access.rescan = false;
                }
            },
            |bound| {
                if let Bound::Sources { access, .. } = bound {
                    access.broad_rescan = false;
                }
            },
            |bound| {
                if let Bound::Sources { revision, .. } = bound {
                    *revision = 0;
                }
            },
            |bound| {
                if let Bound::Sources { complete, .. } = bound {
                    *complete = false;
                }
            },
            |bound| {
                if let Bound::Sources { sources, .. } = bound {
                    sources.push(sources[0].clone());
                }
            },
        ];
        for change in changes {
            let mut bound = rescan_overview();
            change(&mut bound);
            assert!(bound.action(Command::PreviewBroadMemoryRescan).is_err());
        }
        let mut quick_only = rescan_overview();
        if let Bound::Sources { access, .. } = &mut quick_only {
            access.broad_rescan = false;
        }
        assert!(matches!(
            quick_only.action(Command::PreviewMemoryRescan),
            Ok(Action::PreviewRescan { .. })
        ));
        assert!(
            sources(true)
                .action(Command::PreviewBroadMemoryRescan)
                .is_err()
        );
        assert!(
            metadata()
                .action(Command::PreviewBroadMemoryRescan)
                .is_err()
        );
        assert!(
            inspected(|_| {})
                .1
                .action(Command::PreviewBroadMemoryRescan)
                .is_err()
        );
    }

    #[test]
    fn broad_start_status_and_cancel_never_accept_quick_or_unreviewed_proofs() {
        let proof = ContentDigest::of(b"broad-preview");
        let preview = || Bound::BroadRescanReview {
            space: "host-selected".into(),
            expected: 7,
            proof,
        };
        let pending = || Bound::BroadRescanPending { proof };
        assert!(matches!(preview().action(Command::BroadRescanMemory),
            Ok(Action::BroadRescan { space, expected: 7, proof: held }) if space == "host-selected" && held == proof));
        assert!(matches!(pending().action(Command::BroadMemoryRescanStatus),
            Ok(Action::BroadRescanStatus { proof: held }) if held == proof));
        assert!(matches!(pending().action(Command::CancelBroadMemoryRescan),
            Ok(Action::CancelBroadRescan { proof: held }) if held == proof));
        for command in [
            Command::PreviewMemoryRescan,
            Command::RescanMemory,
            Command::MemoryRescanStatus,
            Command::BroadMemoryRescanStatus,
            Command::CancelBroadMemoryRescan,
        ] {
            assert!(preview().action(command).is_err());
        }
        for command in [
            Command::PreviewMemoryRescan,
            Command::RescanMemory,
            Command::MemoryRescanStatus,
            Command::PreviewBroadMemoryRescan,
            Command::BroadRescanMemory,
        ] {
            assert!(pending().action(command).is_err());
        }
        for command in [
            Command::BroadRescanMemory,
            Command::BroadMemoryRescanStatus,
            Command::CancelBroadMemoryRescan,
        ] {
            assert!(rescan_overview().action(command).is_err());
        }
        for command in [
            Command::PreviewBroadMemoryRescan,
            Command::BroadRescanMemory,
            Command::BroadMemoryRescanStatus,
            Command::CancelBroadMemoryRescan,
        ] {
            assert!(
                Bound::RescanReview {
                    space: "host-selected".into(),
                    expected: 7,
                    proof
                }
                .action(command)
                .is_err()
            );
        }
        for command in [
            Command::BroadRescanMemory,
            Command::BroadMemoryRescanStatus,
            Command::CancelBroadMemoryRescan,
        ] {
            assert!(Bound::RescanPending { proof }.action(command).is_err());
        }
    }

    #[test]
    fn broad_commands_all_require_fresh_bound_sharing_authority() {
        let now = Instant::now();
        let proof = ContentDigest::of(b"broad-preview");
        for step in 0..4 {
            for (sharing, until) in [
                (None, now + Duration::from_secs(5)),
                (Some(NonZeroU64::MIN), now),
            ] {
                let (bound, command) = match step {
                    0 => (rescan_overview(), Command::PreviewBroadMemoryRescan),
                    1 => (
                        Bound::BroadRescanReview {
                            space: "host-selected".into(),
                            expected: 7,
                            proof,
                        },
                        Command::BroadRescanMemory,
                    ),
                    2 => (
                        Bound::BroadRescanPending { proof },
                        Command::BroadMemoryRescanStatus,
                    ),
                    _ => (
                        Bound::BroadRescanPending { proof },
                        Command::CancelBroadMemoryRescan,
                    ),
                };
                let page = Authority {
                    grant: NonZeroU64::MIN,
                    sharing,
                    until,
                    state: Binding::Memory(bound),
                };
                assert!(matches!(
                    page.resolve(command, now),
                    Err(Status::RefreshRequired)
                ));
            }
        }
    }

    #[test]
    fn broad_projection_keeps_progress_cancellation_and_the_publication_race_receipt() -> TestResult
    {
        let proof = ContentDigest::of(b"broad-preview");
        let preview = || Outcome::BroadRescanPreview {
            space: "host-selected".into(),
            expected: 7,
            provider: "selected-provider".into(),
            model: "selected-model".into(),
            origin: Some("https://example.test".into()),
            proof,
        };
        let shown = project(rescan_reply(preview(), false)?, None, known(true))
            .map_err(|_| "preview refused")?;
        assert!(
            matches!(shown.result, View::BroadMemoryRescanPreview { space, provider, model, origin }
            if space == "host-selected" && provider == "selected-provider" && model == "selected-model"
                && origin.as_deref() == Some("https://example.test"))
        );
        assert!(
            matches!(shown.next, Some(Binding::Memory(Bound::BroadRescanReview { expected: 7, proof: held, .. })) if held == proof)
        );
        for (completed, pages) in [(0, 0), (1, 4), (4, 4)] {
            let pending = project(
                rescan_reply(
                    Outcome::BroadRescanPending {
                        proof,
                        completed,
                        pages,
                    },
                    false,
                )?,
                None,
                known(true),
            )
            .map_err(|_| "pending refused")?;
            assert!(
                matches!(pending.result, View::BroadMemoryRescanPending { completed: done, pages: total } if done == completed && total == pages)
            );
            assert!(
                matches!(pending.next, Some(Binding::Memory(Bound::BroadRescanPending { proof: held })) if held == proof)
            );
        }
        let receipt = |cancelled, added| Outcome::BroadRescanned {
            scanned: 8,
            skipped: 2,
            added,
            existing: if cancelled { 0 } else { 3 },
            limited: true,
            completed: if cancelled { 2 } else { 4 },
            pages: 4,
            cancelled,
        };
        // A winning cancel creates no candidates; a losing cancel can return the published receipt.
        for (cancelled, added) in [(true, 0), (false, 2)] {
            let done = project(
                rescan_reply(receipt(cancelled, added), false)?,
                None,
                known(true),
            )
            .map_err(|_| "receipt refused")?;
            assert!(
                matches!(done.result, View::BroadMemoryRescanned { scanned: 8, skipped: 2, added: kept, existing,
                limited: true, completed, pages: 4, cancelled: stopped }
                    if kept == added && stopped == cancelled
                        && existing == (if cancelled { 0 } else { 3 })
                        && completed == (if cancelled { 2 } else { 4 }))
            );
            assert!(done.next.is_none());
        }
        for (completed, pages) in [(1, 0), (5, 4), (0, 5)] {
            assert!(matches!(
                project(
                    rescan_reply(
                        Outcome::BroadRescanPending {
                            proof,
                            completed,
                            pages
                        },
                        false
                    )?,
                    None,
                    known(true)
                ),
                Err(Status::Unavailable)
            ));
        }
        assert!(matches!(
            project(rescan_reply(receipt(true, 1), false)?, None, known(true)),
            Err(Status::Unavailable)
        ));
        for outcome in [
            Outcome::BroadRescanned {
                scanned: 8,
                skipped: 2,
                added: 0,
                existing: 1,
                limited: false,
                completed: 2,
                pages: 4,
                cancelled: true,
            },
            Outcome::BroadRescanned {
                scanned: 8,
                skipped: 2,
                added: 0,
                existing: 0,
                limited: false,
                completed: 2,
                pages: 4,
                cancelled: false,
            },
        ] {
            assert!(matches!(
                project(rescan_reply(outcome, false)?, None, known(true)),
                Err(Status::Unavailable)
            ));
        }
        let mut quick_only = known(true);
        quick_only.broad_rescan = false;
        let mut missing_base = known(true);
        missing_base.rescan = false;
        let mut missing_spaces = known(true);
        missing_spaces.spaces = false;
        for (partial, features) in [
            (true, known(true)),
            (false, known(false)),
            (false, quick_only),
            (false, missing_base),
            (false, missing_spaces),
        ] {
            for outcome in [
                preview(),
                Outcome::BroadRescanPending {
                    proof,
                    completed: 0,
                    pages: 0,
                },
                receipt(false, 2),
            ] {
                assert!(matches!(
                    project(rescan_reply(outcome, partial)?, None, features),
                    Err(Status::Unavailable)
                ));
            }
        }
        assert!(
            project(
                rescan_reply(
                    Outcome::Rescanned {
                        scanned: 1,
                        skipped: 0,
                        added: 1,
                        existing: 0,
                        limited: false
                    },
                    false
                )?,
                None,
                quick_only
            )
            .is_ok()
        );
        Ok(())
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

    /// The conversation reads two spaces and writes into the first.
    fn inspected(change: impl FnOnce(&mut AssistantMemoryProfileView)) -> (View, Bound) {
        let source = |space: &str| harw_protocol::uia::AssistantMemoryProfileSource {
            space: space.into(),
            kind: AssistantMemorySourceKind::Personal,
            residence: AssistantMemorySourceResidence::Host,
            online: true,
            writable: true,
            locked: None,
            verified_at: None,
        };
        let mut profile = AssistantMemoryProfileView {
            preset: AssistantMemoryPreset::CloudPersonal,
            class: harw_protocol::uia::AssistantConversationClass::Cloud,
            revision: 6,
            pinned: true,
            automatic_recall: true,
            automatic_recall_available: true,
            narrowed: None,
            selection_revision: 3,
            read: vec!["work".into(), "home".into()],
            write: Some("work".into()),
            sources: vec![source("home"), source("unused"), source("work")],
            runtime_node: "host".into(),
            processor: None,
            transcript: harw_protocol::uia::AssistantMemoryTranscript {
                residence: AssistantTranscriptResidence::Host,
                synced: true,
            },
            disclosure: AssistantMemoryDisclosure::PerApproval,
            retention: AssistantMemoryRetention::Unknown,
            capture: None,
            allowed_presets: vec![AssistantMemoryPreset::CloudPersonal],
            can_change: true,
        };
        change(&mut profile);
        project_profile(profile, full_access(true), false)
    }

    fn full_access(share: bool) -> Access {
        Access {
            view: true,
            save: true,
            forget: true,
            select: true,
            revoke: true,
            share,
            release: share,
            rescan: share,
            broad_rescan: share,
            settings: share,
        }
    }

    fn pin(bound: Bound, choice: Choice) -> Result<Option<Narrowing>, Status> {
        match bound.action(Command::SelectMemoryProfile { choice })? {
            Action::Profile {
                action:
                    Profile::Select {
                        expected: 6,
                        preset: AssistantMemoryPreset::CloudPersonal,
                        automatic_recall: true,
                        narrowed,
                    },
            } => Ok(narrowed),
            _ => Err(Status::Unavailable),
        }
    }

    fn only(read: &[u32], write: bool) -> Choice {
        Choice::Only {
            read: read.to_vec(),
            write,
        }
    }

    #[test]
    fn a_profile_opens_only_after_the_negotiated_overview() {
        assert!(sources(false).action(Command::MemoryProfile).is_err());
        assert!(metadata().action(Command::MemoryProfile).is_err());
        for bound in [sources(true), inspected(|_| {}).1] {
            assert!(matches!(
                bound.action(Command::MemoryProfile),
                Ok(Action::Profile {
                    action: Profile::Inspect
                })
            ));
        }
        assert!(pin(sources(true), Choice::NoMemory).is_err());
    }

    #[test]
    fn a_profile_reply_is_refused_without_the_negotiated_extension() -> TestResult {
        let reply = || -> Result<AssistantMemoryReply, serde_json::Error> {
            let now = Timestamp::UNIX_EPOCH;
            let profile = serde_json::json!({
                "preset": "cloud_personal", "class": "cloud", "revision": 0,
                "pinned": false, "automatic_recall": false,
                "automatic_recall_available": false, "selection_revision": 0,
                "read": [], "sources": [], "runtime_node": "host",
                "transcript": {"residence": "host", "synced": true},
                "disclosure": "per_approval", "retention": {"kind": "unknown"},
                "allowed_presets": ["cloud_personal"], "can_change": true,
            });
            serde_json::from_value(serde_json::json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "host", "issuer_key_fingerprint": vec![1; 32],
                            "tenant": "home", "user_id": "owner",
                        },
                        "instance_id": "research",
                    },
                    "coordinator": {
                        "node": "host", "key_fingerprint": vec![2; 32], "epoch": 1,
                    },
                },
                "definition": {
                    "id": "research", "revision": 1,
                    "digest": harw_types::ContentDigest::of(b"definition"),
                },
                "config_revision": 1,
                "grant_revision": 1,
                "sharing_revision": 1,
                "checked_at": now,
                "expires_at": now + SignedDuration::from_secs(60),
                "access": {
                    "view": true, "save": true, "forget": true, "select": true, "revoke": true,
                },
                "writable": true,
                "partial": false,
                "result": {"kind": "profile", "profile": profile},
            }))
        };
        assert!(matches!(
            project(reply()?, None, known(false)),
            Err(Status::Unavailable)
        ));
        assert!(
            project(reply()?, None, known(true)).is_ok_and(|page| matches!(
                page.result,
                View::MemoryProfile { profile, .. }
                    if profile.scope == Scope::FollowsDevice && !profile.pinned
            ))
        );
        Ok(())
    }

    #[test]
    fn a_choice_repeats_the_shown_revision_and_only_makes_the_profile_smaller() {
        let limit = |read: &[&str], write: Option<&str>| {
            Some(Narrowing {
                read: read.iter().map(|name| (*name).to_owned()).collect(),
                write: write.map(str::to_owned),
            })
        };
        let choose = |choice| pin(inspected(|_| {}).1, choice);
        assert!(choose(Choice::NoMemory) == Ok(limit(&[], None)));
        // Position 0 is "home", 2 is "work". The host's order is kept.
        assert!(choose(only(&[0], true)) == Ok(limit(&["home"], Some("work"))));
        assert!(choose(only(&[0, 2], false)) == Ok(limit(&["work", "home"], None)));
        assert!(choose(only(&[], true)) == Ok(limit(&[], Some("work"))));
        // Unused, twice, nothing left, nothing changed, already following.
        for refused in [
            only(&[1], true),
            only(&[0, 0], false),
            only(&[], false),
            only(&[2, 0], true),
            Choice::FollowSelection,
        ] {
            assert!(choose(refused) == Err(Status::Denied));
        }
        assert!(choose(only(&[3], true)) == Err(Status::RefreshRequired));
    }

    #[test]
    fn a_limited_profile_offers_the_selection_again_but_never_a_new_target() {
        let limited = || {
            inspected(|profile| {
                profile.read = vec!["home".into()];
                profile.write = None;
                profile.narrowed = Some(Narrowing {
                    read: vec!["home".into()],
                    write: None,
                });
            })
        };
        assert!(matches!(limited().0, View::MemoryProfile { profile, .. }
            if profile.scope == Scope::Narrowed));
        assert!(pin(limited().1, Choice::FollowSelection) == Ok(None));
        for refused in [only(&[], true), only(&[2], false), only(&[0], false)] {
            assert!(pin(limited().1, refused) == Err(Status::Denied));
        }
        let nothing = || {
            inspected(|profile| {
                profile.read.clear();
                profile.write = None;
                profile.narrowed = Some(Narrowing {
                    read: vec![],
                    write: None,
                });
            })
        };
        assert!(matches!(nothing().0, View::MemoryProfile { profile, .. }
            if profile.scope == Scope::NoMemory));
        assert!(pin(nothing().1, Choice::NoMemory) == Err(Status::Denied));
        assert!(pin(nothing().1, Choice::FollowSelection) == Ok(None));
    }

    #[test]
    fn a_device_without_the_right_or_the_full_view_changes_nothing() {
        let (view, fixed) = inspected(|profile| profile.can_change = false);
        assert!(matches!(view, View::MemoryProfile { profile, .. } if !profile.can_change));
        assert!(pin(fixed, Choice::NoMemory) == Err(Status::Denied));
        let mut denied = inspected(|_| {}).1;
        if let Bound::Profile { access, .. } = &mut denied {
            access.select = false;
        }
        assert!(pin(denied, Choice::NoMemory) == Err(Status::Denied));
    }

    /// One entry that this device reads, with one other Owner device.
    fn rights(checked: Timestamp) -> Result<(View, Bound), harw_types::InvalidId> {
        let list = RightsOutcome::List {
            can_grant: true,
            rows: vec![AssistantMemoryGrantRow {
                space: "house".into(),
                fact: Some("heating".into()),
                revision: Some(2),
                selected: false,
                held: vec![AssistantMemoryHeldRight {
                    right: WireDeviceRight::Read,
                    revision: 6,
                    expires_at: None,
                    state: AssistantMemoryGrantState::Active,
                    provider: None,
                    model: None,
                }],
                available: vec![WireDeviceRight::Inference],
                renew: vec![WireDeviceRight::Inference],
            }],
            next_offset: None,
            devices: vec![DeviceId::try_from_str("tablet")?],
            proposals: vec![],
        };
        Ok(project_rights(list, full_access(true), checked))
    }

    fn proposed(right: DeviceRight, device: Option<u32>, days: Option<u16>) -> Command {
        Command::PreviewMemoryGrant {
            index: 0,
            right,
            device,
            days,
            processor: None,
        }
    }

    fn release_to(index: u32, processor: Option<ReleaseProcessor>) -> Command {
        Command::PreviewMemoryGrant {
            index,
            right: DeviceRight::DeviceInference,
            device: None,
            days: None,
            processor,
        }
    }

    fn remote(origin: &str) -> ReleaseProcessor {
        ReleaseProcessor::Remote {
            provider: "provider".into(),
            model: "small".into(),
            origin: origin.into(),
            binding: "ab".repeat(32),
        }
    }

    #[test]
    fn rights_open_only_after_the_negotiated_overview() {
        assert!(sources(false).action(Command::MemoryGrants).is_err());
        assert!(metadata().action(Command::MemoryGrants).is_err());
        assert!(sources(false).rights_page(&Command::MemoryGrants).is_none());
        assert!(metadata().rights_page(&Command::MemoryGrants).is_none());
        assert!(
            sources(true)
                .rights_page(&Command::MemoryGrants)
                .is_some_and(|page| page.rights == Some(0) && page.releases == Some(0))
        );
        for bound in [sources(true), metadata()] {
            let confirm = Command::ConfirmMemoryGrant { acknowledged: true };
            assert!(bound.action(confirm).is_err());
        }
    }

    #[test]
    fn only_an_offered_right_is_proposed_and_only_another_device_has_an_end() -> TestResult {
        let now = Timestamp::now();
        let ask = |command| -> Result<Result<Action, Status>, harw_types::InvalidId> {
            Ok(rights(now)?.1.action(command))
        };
        assert!(matches!(
            ask(proposed(DeviceRight::Inference, None, None))?,
            Ok(Action::Rights { action: Rights::Propose { offer } })
                if offer.device.is_none() && offer.expires_at.is_none()
        ));
        let end = now.checked_add(SignedDuration::from_hours(7 * 24))?;
        assert!(matches!(
            ask(proposed(DeviceRight::Read, Some(0), Some(7)))?,
            Ok(Action::Rights { action: Rights::Propose { offer } })
                if offer.expires_at == Some(end)
                    && offer.device.as_ref().is_some_and(|device| device.as_str() == "tablet")
        ));
        for refused in [
            proposed(DeviceRight::Inference, None, Some(7)),
            proposed(DeviceRight::Read, None, None),
            proposed(DeviceRight::Outreach, Some(0), None),
            proposed(DeviceRight::Read, Some(0), Some(0)),
            Command::Next,
        ] {
            assert!(ask(refused)? == Err(Status::Denied));
        }
        assert!(ask(proposed(DeviceRight::Read, Some(1), None))? == Err(Status::RefreshRequired));
        let withdraw = |right| Command::WithdrawMemoryGrant { index: 0, right };
        assert!(matches!(
            ask(withdraw(DeviceRight::Read))?,
            Ok(Action::Rights {
                action: Rights::Withdraw {
                    right: WireDeviceRight::Read,
                    expected: 6,
                    ..
                }
            })
        ));
        assert!(ask(withdraw(DeviceRight::Inference))? == Err(Status::RefreshRequired));
        let mut viewer = rights(now)?.1;
        if let Bound::Grants { access, .. } = &mut viewer {
            access.revoke = false;
        }
        assert!(viewer.action(withdraw(DeviceRight::Read)) == Err(Status::Denied));
        Ok(())
    }

    #[test]
    fn a_disclosure_is_confirmed_only_as_shown_and_with_its_consequence() {
        let now = Timestamp::now();
        let proof = harw_types::ContentDigest::of(b"proof");
        let offer = |right| Offer {
            space: "house".into(),
            fact: Some("heating".into()),
            right,
            device: None,
            expires_at: None,
        };
        let page = |right: WireDeviceRight| {
            let model = right.discloses().then(|| "small".to_owned());
            let result = RightsOutcome::Proposal {
                offer: offer(right),
                record_revision: Some(2),
                shared: false,
                provider: model.clone(),
                model,
                expires_at: None,
                replaces: None,
                proof,
            };
            project_rights(result, full_access(true), now)
        };
        for (right, agreed) in [
            (WireDeviceRight::Read, false),
            (WireDeviceRight::Inference, true),
            (WireDeviceRight::Outreach, true),
        ] {
            let confirm = |acknowledged| Command::ConfirmMemoryGrant { acknowledged };
            assert!(page(right).1.action(confirm(!agreed)) == Err(Status::Denied));
            let expected = Action::Rights {
                action: Rights::Approve {
                    offer: offer(right),
                    acknowledged: agreed,
                    proof,
                },
            };
            assert!(page(right).1.action(confirm(agreed)) == Ok(expected));
        }
    }

    #[test]
    fn a_use_on_this_phone_names_one_entry_and_one_processor() -> TestResult {
        let now = Timestamp::now();
        let ask = |command| -> Result<Result<Action, Status>, harw_types::InvalidId> {
            Ok(rights(now)?.1.action(command))
        };
        let origin = "https://api.example";
        for processor in [ReleaseProcessor::OnDevice, remote(origin)] {
            assert!(matches!(
                ask(release_to(0, Some(processor.clone())))?,
                Ok(Action::Release { action: Release::Propose { offer } })
                    if offer.space == "house"
                        && offer.fact == "heating"
                        && offer.expected == 2
                        && ReleaseProcessor::from(offer.processor.clone()) == processor
            ));
        }
        assert!(ask(release_to(0, None))? == Err(Status::Denied));
        assert!(ask(release_to(0, Some(remote("api.example"))))? == Err(Status::Denied));
        assert!(
            ask(release_to(1, Some(ReleaseProcessor::OnDevice)))? == Err(Status::RefreshRequired)
        );
        // Only this device gets it, without an end, and no other right has it.
        for (right, device, days) in [
            (DeviceRight::DeviceInference, Some(0), None),
            (DeviceRight::DeviceInference, None, Some(7)),
            (DeviceRight::Inference, None, None),
        ] {
            let refused = Command::PreviewMemoryGrant {
                index: 0,
                right,
                device,
                days,
                processor: Some(ReleaseProcessor::OnDevice),
            };
            assert!(ask(refused)? == Err(Status::Denied));
        }
        let mut space = rights(now)?.1;
        if let Bound::Grants { rows, .. } = &mut space {
            rows[0].fact = None;
            rows[0].revision = None;
        }
        let command = release_to(0, Some(ReleaseProcessor::OnDevice));
        assert!(space.action(command) == Err(Status::Denied));
        // A listed entry of a project can get it too, on a page with texts.
        let listed = |allowed| {
            let mut bound = metadata();
            if let Bound::Rows { access, rows, .. } = &mut bound {
                access.view = allowed;
                access.share = allowed;
                rows[0].project = true;
            }
            bound.action(release_to(0, Some(ReleaseProcessor::OnDevice)))
        };
        assert!(matches!(
            listed(true),
            Ok(Action::Release { action: Release::Propose { offer } }) if offer.expected == 4
        ));
        assert!(listed(false) == Err(Status::Denied));
        Ok(())
    }

    fn released_to(revision: u64, processor: WireProcessor) -> AssistantMemoryReleaseRow {
        AssistantMemoryReleaseRow {
            offer: ReleaseOffer {
                space: "house".into(),
                fact: "heating".into(),
                expected: 2,
                processor,
            },
            project: false,
            revision,
            expires_at: None,
            state: AssistantMemoryGrantState::Ended,
        }
    }

    fn releases(access: Access) -> Result<(View, Bound), Status> {
        let list = Releases::List {
            can_release: true,
            rows: vec![
                released_to(7, WireProcessor::OnDevice),
                released_to(9, remote("https://api.example").try_into()?),
            ],
            next_offset: None,
        };
        project_releases(list, access, Timestamp::now())
    }

    #[test]
    fn a_withdrawal_names_the_processor_and_revision_of_its_own_row() {
        let withdraw = |index| Command::WithdrawMemoryGrant {
            index,
            right: DeviceRight::DeviceInference,
        };
        let ask = |access, index| -> Result<Action, Status> {
            releases(access)?.1.action(withdraw(index))
        };
        assert!(matches!(
            ask(full_access(true), 1),
            Ok(Action::Release {
                action: Release::Withdraw {
                    processor: WireProcessor::Remote { .. },
                    expected: 9,
                    ..
                }
            })
        ));
        assert!(ask(full_access(true), 2) == Err(Status::RefreshRequired));
        let viewer = Access {
            revoke: false,
            ..full_access(true)
        };
        assert!(ask(viewer, 0) == Err(Status::Denied));
    }

    #[test]
    fn a_use_on_this_phone_is_confirmed_exactly_as_shown() -> TestResult {
        let proof = harw_types::ContentDigest::of(b"proof");
        let api: WireProcessor = remote("https://api.example")
            .try_into()
            .map_err(|_| "invalid processor")?;
        for (processor, leaves) in [(WireProcessor::OnDevice, false), (api, true)] {
            let offer = released_to(1, processor).offer;
            let page = || {
                let proposal = Releases::Proposal {
                    offer: offer.clone(),
                    project: false,
                    shared: false,
                    expires_at: None,
                    replaces: None,
                    proof,
                };
                project_releases(proposal, full_access(true), Timestamp::now())
                    .map_err(|_| "no preview")
            };
            assert!(matches!(
                page()?.0,
                View::MemoryGrantPreview {
                    right: DeviceRight::DeviceInference,
                    processor: Some(_),
                    model: None,
                    ..
                }
            ));
            let confirm = |acknowledged| Command::ConfirmMemoryGrant { acknowledged };
            assert!(page()?.1.action(confirm(!leaves)) == Err(Status::Denied));
            let expected = Action::Release {
                action: Release::Approve {
                    offer: offer.clone(),
                    acknowledged: leaves,
                    proof,
                },
            };
            assert!(page()?.1.action(confirm(leaves)) == Ok(expected));
        }
        Ok(())
    }

    #[test]
    fn an_owner_page_never_takes_a_released_text() {
        let released = Releases::Released {
            row: AssistantMemoryRow {
                space: "house".into(),
                fact: "heating".into(),
                project: false,
                revision: 2,
                updated: Timestamp::UNIX_EPOCH,
                can_save: false,
                read_revision: 1,
                inference_revision: None,
                outreach_revision: None,
                inference: false,
                outreach: false,
            },
            grant_revision: 3,
            text: "Boiler in the cellar".into(),
            expires_at: Timestamp::now(),
        };
        assert!(matches!(
            project_releases(released, full_access(true), Timestamp::now()),
            Err(Status::Unavailable)
        ));
    }

    #[test]
    fn a_failed_list_of_releases_is_unknown_and_never_empty() -> TestResult {
        let page = || -> Result<Projection, harw_types::InvalidId> {
            let (result, next) = rights(Timestamp::now())?;
            Ok(Projection {
                grant: NonZeroU64::MIN,
                sharing: Some(NonZeroU64::MIN),
                lifetime: 5,
                result,
                next: Some(Binding::Memory(next)),
            })
        };
        let shown = |view| match view {
            View::MemoryGrants { rows, releases, .. } => (rows.len(), releases),
            _ => (0, None),
        };
        let lost = with_releases(page()?, Err(Status::Unavailable));
        assert!(matches!(shown(lost.result), (1, Some(found)) if !found.loaded));
        let without = with_releases(page()?, Err(Status::Denied));
        assert!(matches!(shown(without.result), (1, None)));
        let (result, next) = releases(full_access(true)).map_err(|_| "no list")?;
        let found = Projection {
            grant: NonZeroU64::MIN,
            sharing: Some(NonZeroU64::MIN),
            lifetime: 3,
            result,
            next: Some(Binding::Memory(next)),
        };
        let both = with_releases(page()?, Ok(found));
        assert_eq!(both.lifetime, 3);
        assert!(matches!(shown(both.result), (1, Some(found))
            if found.loaded && found.can_release && found.rows.len() == 2 && !found.continued));
        // A later page of the other rights is no empty list of releases.
        let later = without_more_releases(page()?, true);
        assert!(matches!(shown(later.result), (1, Some(found))
            if found.continued && found.can_release && found.rows.is_empty()));
        let denied = without_more_releases(page()?, false);
        assert!(matches!(shown(denied.result), (1, None)));
        Ok(())
    }

    /// One space that keeps its entries for 90 days.
    fn tuned(access: Access) -> (View, Bound) {
        let list = SettingsOutcome::List {
            rows: vec![AssistantMemorySettingsRow {
                space: "house".into(),
                shared: false,
                settings: Rules {
                    retain_days: Some(90),
                    review_days: Some(30),
                    ..Rules::default()
                },
                revision: 3,
                review_due: 2,
                review: vec!["heating".into()],
            }],
        };
        project_settings(list, access)
    }

    fn keep(space: u32, retain_days: Option<u16>) -> Command {
        Command::PreviewMemorySettings {
            space,
            learning: MobileMemoryLearning::Off,
            retain_days,
            review_days: Some(30),
        }
    }

    #[test]
    fn settings_open_only_after_the_negotiated_overview() {
        assert!(sources(false).action(Command::MemorySettings).is_err());
        assert!(metadata().action(Command::MemorySettings).is_err());
        assert!(matches!(
            sources(true).action(Command::MemorySettings),
            Ok(Action::Settings {
                action: Settings::List
            })
        ));
        for bound in [sources(true), metadata(), tuned(full_access(true)).1] {
            assert!(bound.action(Command::ConfirmMemorySettings).is_err());
        }
    }

    #[test]
    fn an_overview_that_cannot_replace_the_selection_still_shows_the_settings() -> TestResult {
        let reply = || -> Result<AssistantMemoryReply, serde_json::Error> {
            let now = Timestamp::UNIX_EPOCH;
            serde_json::from_value(serde_json::json!({
                "instance": {
                    "key": {
                        "scope": {
                            "issuer": "host", "issuer_key_fingerprint": vec![1; 32],
                            "tenant": "home", "user_id": "owner",
                        },
                        "instance_id": "research",
                    },
                    "coordinator": {
                        "node": "host", "key_fingerprint": vec![2; 32], "epoch": 1,
                    },
                },
                "definition": {
                    "id": "research", "revision": 1,
                    "digest": harw_types::ContentDigest::of(b"definition"),
                },
                "config_revision": 1,
                "grant_revision": 1,
                "sharing_revision": 1,
                "checked_at": now,
                "expires_at": now + SignedDuration::from_secs(60),
                "access": {
                    "view": true, "save": true, "forget": true, "select": true, "revoke": true,
                },
                "writable": true,
                "partial": false,
                "result": {
                    "kind": "overview", "sources": [], "can_select": false, "revision": 1,
                    "read": [], "write": null,
                },
            }))
        };
        for share in [true, false] {
            assert!(
                project(reply()?, None, known(share)).is_ok_and(|page| matches!(
                    page.result,
                    View::Sources { access, .. } if !access.select && access.settings == share
                ))
            );
        }
        Ok(())
    }

    #[test]
    fn new_settings_are_only_previewed_and_an_earlier_end_needs_the_right_to_delete() {
        let ask = |access, command| tuned(access).1.action(command);
        let owner = full_access(true);
        assert!(matches!(
            ask(owner, keep(0, Some(7))),
            Ok(action @ Action::Settings {
                action: Settings::Preview { expected: 3, .. }
            }) if !action.writes()
        ));
        for refused in [Some(90), Some(0), Some(3651)] {
            assert!(ask(owner, keep(0, refused)) == Err(Status::Denied));
        }
        assert!(ask(owner, keep(1, None)) == Err(Status::RefreshRequired));
        let keeper = Access {
            forget: false,
            ..owner
        };
        assert!(ask(keeper, keep(0, Some(7))) == Err(Status::Denied));
        assert!(ask(keeper, keep(0, None)).is_ok());
        let viewer = Access {
            settings: false,
            ..owner
        };
        assert!(ask(viewer, keep(0, None)) == Err(Status::Denied));
        assert!(matches!(tuned(owner).0, View::MemorySettings { rows, .. }
            if rows[0].review_due == 2 && rows[0].review.len() == 1));
    }

    #[test]
    fn settings_are_confirmed_exactly_as_the_host_previewed_them() {
        let proof = harw_types::ContentDigest::of(b"proof");
        let settings = Rules {
            learning: AssistantMemoryLearning::Manual,
            retain_days: Some(7),
            review_days: None,
        };
        let page = || {
            let preview = SettingsOutcome::Preview {
                space: "house".into(),
                settings,
                revision: 3,
                removes: 4,
                proof,
            };
            project_settings(preview, full_access(true))
        };
        assert!(matches!(
            page().0,
            View::MemorySettingsPreview {
                learning: MobileMemoryLearning::Manual,
                retain_days: Some(7),
                review_days: None,
                revision: 3,
                removes: 4,
                ..
            }
        ));
        let expected = Action::Settings {
            action: Settings::Configure {
                space: "house".into(),
                expected: 3,
                settings,
                proof,
            },
        };
        assert!(page().1.action(Command::ConfirmMemorySettings) == Ok(expected));
        assert!(page().1.action(keep(0, None)) == Err(Status::Denied));
        assert!(page().1.action(Command::MemorySettings).is_ok());
    }
}
