//! Short, separately authorized owner reviews. Keep only the selected grant,
//! opaque references and exact versions between requests. A decision consumes
//! the full snapshot, even after an uncertain network or storage outcome.
mod changes;
mod projection;
mod recurring;
mod settings;
mod watch;
pub(super) use watch::InboxWatch;
#[cfg(test)]
mod tests;

use std::num::NonZeroU64;

use harw_protocol::uia::{
    AssistantAutomationAction as Automate, AssistantAutomationReply as Automations,
    AssistantAutomationRow, AssistantGoalPriority as Priority, AssistantGoalRow as GoalRow,
    AssistantLearningAction as Learn, AssistantLearningReply as Learned,
    AssistantLearningResult as Decision, AssistantMemoryAccess as Access,
    AssistantMemoryAction as Memory, AssistantMemoryGrantAction as Rights,
    AssistantMemoryGrantOffer as RightOffer, AssistantMemoryGrantResult as RightsView,
    AssistantMemoryGrantRight as DeviceRight, AssistantMemoryGrantRow as RightRow,
    AssistantMemoryHeldRight as HeldRight, AssistantMemoryReply as Remembered,
    AssistantMemoryResult as Facts, AssistantMemoryRight as Right, AssistantMemoryRow as Fact,
    AssistantMemorySettingsAction as Settings, AssistantMemorySettingsRow as SettingsRow,
    AssistantMemorySource as Source, AssistantOutreachAction as Reach,
    AssistantOutreachChange as Restrict, AssistantOutreachContact as Contact,
    AssistantOutreachReply as Reached, AssistantOutreachResult as Options,
    AssistantPlanningAction as Plan, AssistantPlanningChange as Edit,
    AssistantPlanningReply as Planned, AssistantPlanningResult as Goals,
    AssistantScheduleChange as Control, AssistantScheduleKind as Kind, AssistantScheduleRow as Row,
    AssistantScheduleStatus as Status, AssistantSchedulingAction as Schedule,
    AssistantSchedulingReply as ScheduleReply, AssistantSchedulingResult as ScheduleResult,
    AssistantSharedMemoryAction as Shared, AssistantSharedMemoryAssistant as Recipient,
    AssistantSharedMemoryGrant as Share, AssistantSharedMemoryPurpose as Use,
    AssistantSharedMemoryRecord as SharedRecord, AssistantSharedMemoryResult as SharedView,
    AssistantSharedMemoryRight as ShareRight,
};
use harw_tui::hosted::HostedConnector as _;
use harw_types::DeviceId;
use harw_web::assistant::{
    GoalPriority, GrantRight, ManagedChange as Change, ManagementCommand as Op, MemoryRight,
    SharedPurpose, SharedRight,
};
// The parent's alias is hidden by the local `Call`.
use harwness_sdk::RemoteCallErrorKind;
use harwness_sdk::{AssistantRecallSelection, MAX_ASSISTANT_RECALL_FACTS};
use jiff::Timestamp;
use zeroize::Zeroizing;

use super::*;

const BUDGET: Duration = Duration::from_secs(90);
/// Facts of the last pages that one message can still use.
const MAX_OFFERED: usize = 256;

#[derive(Default)]
pub(super) struct Management(Option<Visit>);

struct Visit {
    grant: NonZeroU64,
    share: Option<NonZeroU64>,
    writable: bool,
    until: Instant,
    handles: Vec<(String, Target)>,
    memory_revision: Option<u64>,
    plan_version: Option<(String, u64)>,
    /// This host refused the question for the details of a goal.
    plain_plan: bool,
    /// The own draft goal while it is this page.
    draft: Option<DraftPage>,
    /// Both goals as the host showed them for an activation.
    activation: Option<blake3::Hash>,
    reminder: Option<notebook::ReminderNote>,
    schedule_expiry: Option<Timestamp>,
    outreach: Option<recurring::Outreach>,
    automation: Option<recurring::Automation>,
    access: Option<Access>,
    /// The last memory connection acknowledged the shared memory extension.
    shared: bool,
    /// Host time of the shared listing while that listing is this page.
    shared_at: Option<Timestamp>,
    /// Exact grant and proof the host previewed. They never leave this visit.
    offer: Option<Shared>,
    /// Host time of the rights while they are this page.
    rights_at: Option<Timestamp>,
    /// Approval of the exact right and proof the host proposed, kept alike.
    right_offer: Option<Memory>,
    /// The exact settings and proof the host previewed, kept alike.
    settings_offer: Option<Memory>,
    write_space: Option<String>,
    next: Option<(String, Read)>,
    preview: Option<Proposal>,
}

/// Approved facts of the pages the browser has seen, for one message. Kept
/// apart from the management visit, which every other command ends. The
/// browser names a fact only by the handle of its page.
#[derive(Default)]
pub(super) struct Recall(Vec<Offered>);

struct Offered {
    handle: String,
    grant: NonZeroU64,
    share: NonZeroU64,
    until: Instant,
    row: Fact,
}

enum Target {
    Proposal(String),
    Source(Source),
    Row(Fact),
    Record(Fact),
    Goal(EditTarget),
    Task(EditTarget),
    Schedule {
        row: Row,
        busy: bool,
    },
    Automation(AssistantAutomationRow),
    Contact(Contact),
    Space(String),
    Recipient(Recipient),
    Share {
        space: String,
        row: Share,
    },
    /// One space or record of the rights page without its held rights.
    Right(RightRow),
    Held {
        space: String,
        fact: Option<String>,
        row: HeldRight,
    },
    /// Another device of the owner.
    Device(DeviceId),
    /// One space of the settings page.
    Settings(SettingsRow),
}

struct EditTarget {
    id: String,
    revision: u64,
    edit: bool,
    block: bool,
    /// Present if priority and due date can change. A task has none.
    parts: Option<Parts>,
}

/// Lists of a goal that can change besides its priority and due date.
struct Parts {
    criteria: bool,
    dependencies: bool,
}

/// What the next change of the draft goal refers to. The browser gets neither
/// `create_expected` nor a handle for the current goal.
struct DraftPage {
    create_expected: Option<u64>,
    can_activate: bool,
    /// ID and revision of the released current goal.
    current: Option<(String, u64)>,
}

struct Proposal {
    handle: String,
    digest: blake3::Hash,
    approval: Option<(String, Timestamp)>,
}

enum Read {
    Learn,
    Memory,
    Search(String, u16),
    Record(Fact),
    Plan(u16),
    Draft,
    Scheduling(u16),
    Automation(u16),
    Outreach,
    Shared,
    SharedSpace(String),
    Rights(u16),
    Settings,
}

enum Call {
    Learn(Learn),
    Memory(Memory),
    Plan(Plan),
    Schedule(Schedule),
    Automation(Automate),
    Reach(Reach),
}

enum Answer {
    Learn(Learned),
    /// The flag tells whether this connection acknowledged shared memory.
    Memory(Remembered, bool),
    Plan(Planned),
    Schedule(ScheduleReply),
    Automation(Automations),
    Reach(Reached),
}

impl Session {
    pub(super) async fn manage(
        &mut self,
        op: Op,
        home: &Path,
        access: &BrowserAccess,
    ) -> Result<Value> {
        let mut previous = self.management.0.take();
        let book = std::mem::take(&mut self.notebook);
        if self.chat.pending() {
            return Err(Failure::Unknown);
        }
        let Some(grant) = &self.permissions else {
            return Ok(json!({"status":"unavailable"}));
        };
        if ![
            Capability::Discover,
            Capability::ReadConversation,
            Capability::SendMessage,
        ]
        .iter()
        .all(|cap| grant.capabilities.contains(cap))
        {
            return Ok(json!({"status":"unavailable"}));
        }
        let start = Instant::now();
        // The notebook handle was used up by the page that opened the note.
        let opened = if matches!(&op, Op::Automation {}) {
            previous
                .as_mut()
                .filter(|visit| {
                    visit.grant == grant.grant_revision
                        && visit.until > start
                        && visit.preview.is_none()
                })
                .and_then(|visit| visit.reminder.take())
                .filter(|note| note.until > start)
        } else {
            None
        };
        let lease = self
            .expires
            .min(self.grant_until.ok_or(Failure::Changed)?)
            .min(start + BUDGET);
        let mut visit = if matches!(
            op,
            Op::Learning {}
                | Op::Memory {}
                | Op::Search { .. }
                | Op::Planning {}
                | Op::GoalDraft {}
                | Op::Scheduling { .. }
                | Op::Automation {}
                | Op::Outreach {}
        ) {
            Visit::new(grant.grant_revision, lease)
        } else {
            previous
                .filter(|visit| visit.grant == grant.grant_revision && visit.until > start)
                .ok_or(Failure::Page)?
        };
        if let Op::Scheduling { note: Some(handle) } = &op {
            let note = book.reminder(handle)?;
            visit.until = visit.until.min(note.until);
            visit.reminder = Some(note);
        }
        if let Some(note) = opened {
            visit.until = visit.until.min(note.until);
            visit.reminder = Some(note);
        }
        if visit.preview.is_some() && !matches!(&op, Op::Apply { .. }) {
            return Err(Failure::Review);
        }
        let mut continued = false;
        let mut approve = None;
        let mut writing = false;
        let mut requested = None;
        let call = match op {
            Op::Preview { change } => {
                let (call, summary) = visit.change(&change, grant, None)?;
                let proposal = Proposal {
                    handle: token()?,
                    digest: visit.proof(self, grant, &change)?,
                    approval: None,
                };
                if matches!(
                    &call,
                    Call::Plan(Plan::Preview { .. })
                        | Call::Schedule(Schedule::Preview { .. })
                        | Call::Automation(Automate::Preview { .. })
                        | Call::Reach(Reach::Preview { .. })
                        | Call::Memory(
                            Memory::Shared {
                                action: Shared::Preview { .. }
                            } | Memory::Rights {
                                action: Rights::Propose { .. }
                            } | Memory::Settings {
                                action: Settings::Preview { .. }
                            }
                        )
                ) {
                    approve = Some((proposal, summary, change));
                    call
                } else {
                    let data = self.preview_change(home, &mut visit, proposal, summary, start)?;
                    self.management.0 = Some(visit);
                    return Ok(data);
                }
            }
            Op::Apply { review, change } => {
                let preview = visit.preview.take().ok_or(Failure::Review)?;
                if preview.handle != review
                    || preview.digest != visit.proof(self, grant, &change)?
                {
                    return Err(Failure::Review);
                }
                let (call, _) = visit.change(&change, grant, preview.approval)?;
                if !call.writes() {
                    return Err(Failure::Review);
                }
                if change.needs_device() {
                    self.binding
                        .authorize(
                            home,
                            &review,
                            access.code.as_deref().ok_or(Failure::Review)?,
                        )
                        .map_err(|_| Failure::Review)?;
                }
                writing = true;
                call
            }
            read => {
                let selection = visit.read(read)?;
                continued = matches!(
                    selection,
                    Read::Record(_)
                        | Read::Search(_, 1..)
                        | Read::Plan(1..)
                        | Read::Scheduling(1..)
                        | Read::Automation(1..)
                        | Read::Shared
                        | Read::SharedSpace(_)
                        | Read::Rights(_)
                        | Read::Settings
                );
                let call = match &selection {
                    Read::Learn => Call::Learn(Learn::List),
                    Read::Memory => Call::Memory(Memory::Overview),
                    Read::Search(query, offset) => Call::Memory(Memory::Search {
                        query: query.clone(),
                        offset: *offset,
                    }),
                    Read::Record(row) => Call::Memory(Memory::Get {
                        space: row.space.clone(),
                        fact: row.fact.clone(),
                    }),
                    Read::Plan(offset) if visit.plain_plan => {
                        Call::Plan(Plan::Inspect { offset: *offset })
                    }
                    Read::Plan(offset) => Call::Plan(Plan::InspectAll { offset: *offset }),
                    Read::Draft => Call::Plan(Plan::InspectDraft {}),
                    Read::Scheduling(offset) => {
                        Call::Schedule(Schedule::Inspect { offset: *offset })
                    }
                    Read::Automation(offset) => {
                        Call::Automation(Automate::Page { offset: *offset })
                    }
                    Read::Outreach => Call::Reach(Reach::Inspect),
                    Read::Shared => Call::Memory(Memory::Shared {
                        action: Shared::Spaces,
                    }),
                    Read::SharedSpace(space) => Call::Memory(Memory::Shared {
                        action: Shared::Space {
                            space: space.clone(),
                        },
                    }),
                    Read::Rights(offset) => Call::Memory(Memory::Rights {
                        action: Rights::List { offset: *offset },
                    }),
                    Read::Settings => Call::Memory(Memory::Settings {
                        action: Settings::List,
                    }),
                };
                requested = Some(selection);
                call
            }
        };
        let current = || {
            self.source.verify().is_ok()
                && self.binding.current(home)
                && self.grant_until.is_some_and(|until| until > Instant::now())
                && self.expires > Instant::now()
                && visit.until > Instant::now()
        };
        if !current() {
            return Err(Failure::Expired);
        }
        let watch_delta = match &call {
            Call::Reach(Reach::Apply {
                change: Restrict::Watch { enabled },
                ..
            }) => Some(*enabled),
            _ => None,
        };
        let selected = &self.selection;
        // An older host refuses exactly these requests as invalid data.
        let (mut plain, mut missing) = (false, false);
        let result = match call {
            Call::Learn(action) => self
                .client
                .learning_if_current(selected, visit.grant, action, current)
                .await
                .map(Answer::Learn),
            Call::Memory(action) => self
                .client
                .memory_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(|(reply, shared)| Answer::Memory(reply, shared)),
            Call::Plan(action) => {
                let (grant, share) = (visit.grant, visit.share);
                let mut reply = self
                    .client
                    .planning_if_current(selected, grant, share, action.clone(), &current)
                    .await;
                if matches!(
                    reply,
                    Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
                ) {
                    match action {
                        Plan::InspectAll { offset } => {
                            plain = true;
                            let action = Plan::Inspect { offset };
                            reply = self
                                .client
                                .planning_if_current(selected, grant, share, action, &current)
                                .await;
                        }
                        Plan::InspectDraft {} => missing = true,
                        // No preview and no change is ever sent again.
                        _ => {}
                    }
                }
                reply.map(Answer::Plan)
            }
            Call::Schedule(action) => self
                .client
                .scheduling_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Schedule),
            Call::Automation(action) => {
                let extra = matches!(
                    &action,
                    Automate::Preview {
                        change: harw_protocol::uia::AssistantAutomationChange::RunNow { .. }
                    }
                );
                let reply = self
                    .client
                    .automation_if_current(selected, visit.grant, visit.share, action, current)
                    .await;
                missing = extra
                    && matches!(
                        reply,
                        Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
                    );
                reply.map(Answer::Automation)
            }
            Call::Reach(action) => self
                .client
                .outreach_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Reach),
        };
        let answer = match result {
            Ok(reply) => reply,
            Err(error) => {
                if missing {
                    return Ok(json!({"status":"not_offered"}));
                }
                let failure = Failure::from(error);
                if matches!(failure, Failure::Denied | Failure::Unsupported) {
                    self.refresh_permissions().await?;
                }
                return if writing {
                    Ok(json!({"status":"uncertain"}))
                } else if matches!(
                    failure,
                    Failure::Denied | Failure::Unsupported | Failure::Invalid
                ) {
                    Ok(json!({"status":"unavailable"}))
                } else {
                    Err(failure)
                };
            }
        };
        visit.plain_plan |= plain;

        // SDK validation binds instance, definition and config to this same
        // live selection. Also keep the shorter optional sharing lease here.
        let (checked, expires, revision, share, writable) = match &answer {
            Answer::Schedule(row) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                Some(row.sharing_revision),
                row.writable,
            ),
            Answer::Automation(row) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                Some(row.sharing_revision),
                row.access.reminders || row.access.research,
            ),
            Answer::Reach(row) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                Some(row.sharing_revision),
                row.writable,
            ),
            Answer::Learn(row) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                None,
                true,
            ),
            Answer::Memory(row, _) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                Some(row.sharing_revision),
                row.writable,
            ),
            Answer::Plan(row) => (
                row.checked_at,
                row.expires_at,
                row.grant_revision,
                Some(row.sharing_revision),
                row.writable,
            ),
        };
        if revision != visit.grant
            || visit.share.is_some() && (visit.share != share || visit.writable != writable)
        {
            return Err(Failure::Changed);
        }
        if let Answer::Reach(row) = &answer {
            self.unread_watch.set(row, watch_delta);
        }
        if writing {
            return projection::outcome(answer);
        }
        if let Answer::Memory(reply, shared) = &answer {
            if visit
                .access
                .as_ref()
                .is_some_and(|access| access != &reply.access || visit.shared != *shared)
            {
                return Err(Failure::Changed);
            }
            visit.access = Some(reply.access);
            visit.shared = *shared;
        }
        visit.share = share;
        visit.writable = writable;
        let granted = grant_deadline(start, checked, expires)?;
        let mut until = lease.min(granted);
        if let Some(note) = &visit.reminder {
            until = until.min(note.until);
        }
        if until <= Instant::now() {
            return Err(Failure::Page);
        }
        if let Some((mut proposal, summary, change)) = approve {
            let answer = match answer {
                Answer::Memory(reply, _) => {
                    let (effect, summary) = match reply.result {
                        result @ Facts::Rights { .. } => visit.right_effect(result)?,
                        result @ Facts::Settings { .. } => visit.settings_effect(result)?,
                        result => visit.share_effect(result)?,
                    };
                    // Fingerprint and device confirmation cover the exact
                    // effect and proof of the host.
                    proposal.digest = visit.proof(self, grant, &change)?;
                    visit.until = visit.until.min(until);
                    let mut data =
                        self.preview_change(home, &mut visit, proposal, Some(summary), start)?;
                    data["effect"] = effect;
                    self.management.0 = Some(visit);
                    return Ok(data);
                }
                Answer::Plan(Planned {
                    result:
                        Goals::ReviewActivation {
                            review,
                            review_until,
                            goal,
                            replaces,
                        },
                    ..
                }) => {
                    let (goals, summary) = visit.activation_effect(&goal, replaces.as_deref())?;
                    // The checksum on both devices covers both goals.
                    proposal.digest = visit.proof(self, grant, &change)?;
                    proposal.approval = Some((review, review_until));
                    visit.until =
                        visit
                            .until
                            .min(until)
                            .min(grant_deadline(start, checked, review_until)?);
                    let mut data =
                        self.preview_change(home, &mut visit, proposal, Some(summary), start)?;
                    data["goals"] = goals;
                    self.management.0 = Some(visit);
                    return Ok(data);
                }
                answer => answer,
            };
            match recurring::confirmation(answer, &visit, recurring::quotes_note(&change))? {
                recurring::Confirmation::Review {
                    review,
                    review_until,
                    message,
                    details,
                } => {
                    proposal.approval = Some((review, review_until));
                    visit.until =
                        visit
                            .until
                            .min(until)
                            .min(grant_deadline(start, checked, review_until)?);
                    let mut data =
                        self.preview_change(home, &mut visit, proposal, summary, start)?;
                    if let Some(message) = message {
                        data["message"] = json!(message);
                    }
                    if let Some(details) = details {
                        data["details"] = details;
                    }
                    self.management.0 = Some(visit);
                    return Ok(data);
                }
                recurring::Confirmation::Protected => return Ok(json!({"status":"protected"})),
                recurring::Confirmation::Conflict => return Ok(json!({"status":"conflict"})),
            }
        }
        if continued && visit.until <= Instant::now() {
            return Err(Failure::Page);
        }
        visit.until = until;
        let mut data = visit.project(requested.ok_or(Failure::Page)?, answer)?;
        data["valid_ms"] = json!(visit.until.saturating_duration_since(start).as_millis());
        data["writable"] = json!(writable);
        // A chosen fact waits for its message longer than this page is open.
        let recall = granted
            .min(self.expires)
            .min(self.grant_until.ok_or(Failure::Changed)?);
        if self.recall.offer(&visit, recall) {
            let left = recall.saturating_duration_since(Instant::now()).as_millis();
            if left > 0 {
                data["recall_ms"] = json!(left);
            }
        }
        self.management.0 = Some(visit);
        Ok(data)
    }

    /// The complete message with the chosen facts, or `None` if one of them is
    /// not exactly the shown one any more. Nothing is sent here. Every handle
    /// is used up, whatever the outcome.
    pub(super) async fn recall_text(
        &mut self,
        text: &str,
        facts: &[String],
        home: &Path,
    ) -> Result<Option<Zeroizing<String>>> {
        let offered = std::mem::take(&mut self.recall);
        let grant = self.permissions.as_ref().map(|grant| grant.grant_revision);
        let Some(picked) = offered.picked(facts, grant)? else {
            return Ok(None);
        };
        let mut selection = AssistantRecallSelection::default();
        for item in &picked {
            selection.add(&item.row).map_err(|_| Failure::Invalid)?;
        }
        let message = selection.compose(text).map(Zeroizing::new);
        let message = message.map_err(|_| Failure::Invalid)?;
        let Some(rows) = self.recall_rows(&picked, home).await else {
            // A withdrawn grant must not look like a changed fact.
            self.refresh_permissions().await?;
            return Ok(None);
        };
        Ok(picked
            .iter()
            .all(|item| item.current(&rows))
            .then_some(message))
    }

    /// Metadata of the chosen facts as the host lists them now. `None` after
    /// a failed read.
    async fn recall_rows(&self, picked: &[&Offered], home: &Path) -> Option<Vec<Fact>> {
        let until = picked.iter().map(|item| item.until).min()?;
        let current = || {
            self.source.verify().is_ok()
                && self.binding.current(home)
                && self.grant_until.is_some_and(|until| until > Instant::now())
                && self.expires > Instant::now()
                && until > Instant::now()
        };
        let mut found: Vec<Fact> = Vec::new();
        for item in picked {
            let mut offset = 0;
            // One page often lists several of them.
            while !item.current(&found) {
                if !current() {
                    return None;
                }
                let start = Instant::now();
                let action = Memory::Search {
                    query: item.row.fact.clone(),
                    offset,
                };
                let (reply, _) = self
                    .client
                    .memory_if_current(
                        &self.selection,
                        item.grant,
                        Some(item.share),
                        action,
                        &current,
                    )
                    .await
                    .ok()?;
                if reply.grant_revision != item.grant || reply.sharing_revision != item.share {
                    return None;
                }
                grant_deadline(start, reply.checked_at, reply.expires_at).ok()?;
                let Facts::Records { rows, next_offset } = reply.result else {
                    return None;
                };
                found.extend(
                    rows.into_iter()
                        .filter(|row| picked.iter().any(|item| item.shows(row))),
                );
                match next_offset {
                    Some(next) if next > offset => offset = next,
                    _ => break,
                }
            }
        }
        current().then_some(found)
    }

    fn preview_change(
        &self,
        home: &Path,
        visit: &mut Visit,
        preview: Proposal,
        summary: Option<String>,
        start: Instant,
    ) -> Result<Value> {
        if visit.until <= Instant::now() {
            return Err(Failure::Review);
        }
        let label = self.selection.presentation().ok_or(Failure::Changed)?;
        let device = summary.is_some();
        if let Some(summary) = summary {
            self.binding
                .reviews(
                    home,
                    vec![pairing::Review {
                        id: preview.handle.clone(),
                        summary: format!(
                            "UIA {} · {summary} · Prüfsumme {}",
                            label.instance.key.instance_id.as_str(),
                            preview.digest.to_hex()
                        ),
                    }],
                )
                .map_err(|_| Failure::Review)?;
        }
        let data = json!({"status":"review","review":preview.handle,"device":device,
            "fingerprint":preview.digest.to_hex().to_string(),
            "valid_ms":visit.until.saturating_duration_since(start).as_millis()});
        visit.preview = Some(preview);
        Ok(data)
    }
}

impl Offered {
    fn shows(&self, row: &Fact) -> bool {
        AssistantRecallSelection::unchanged(&self.row, row)
    }

    fn current(&self, rows: &[Fact]) -> bool {
        rows.iter().any(|row| self.shows(row))
    }
}

impl Recall {
    /// Keeps the approved facts of this page. Returns whether it had any.
    fn offer(&mut self, visit: &Visit, until: Instant) -> bool {
        let Some(share) = visit.share else {
            return false;
        };
        let rows: Vec<_> = visit
            .handles
            .iter()
            .filter_map(|(handle, target)| match target {
                Target::Row(row) | Target::Record(row) if row.inference && !row.project => {
                    Some(Offered {
                        handle: handle.clone(),
                        grant: visit.grant,
                        share,
                        until,
                        row: row.clone(),
                    })
                }
                _ => None,
            })
            .collect();
        if rows.is_empty() {
            return false;
        }
        let now = Instant::now();
        self.0
            .retain(|item| item.grant == visit.grant && item.share == share && item.until > now);
        self.0.extend(rows);
        let surplus = self.0.len().saturating_sub(MAX_OFFERED);
        self.0.drain(..surplus);
        true
    }

    /// The facts behind these handles. `None` if one of them is unknown, has
    /// ended or belongs to another grant or sharing revision.
    fn picked(
        &self,
        handles: &[String],
        grant: Option<NonZeroU64>,
    ) -> Result<Option<Vec<&Offered>>> {
        if handles.is_empty()
            || handles.len() > MAX_ASSISTANT_RECALL_FACTS
            || (1..handles.len()).any(|index| handles[..index].contains(&handles[index]))
        {
            return Err(Failure::Invalid);
        }
        let now = Instant::now();
        let picked: Option<Vec<_>> = handles
            .iter()
            .map(|handle| {
                self.0.iter().find(|item| {
                    item.handle == *handle && Some(item.grant) == grant && item.until > now
                })
            })
            .collect();
        Ok(picked.filter(|items| items.iter().all(|item| item.share == items[0].share)))
    }
}

impl Visit {
    fn proof(
        &self,
        session: &Session,
        grant: &AssistantPermissionsReply,
        change: &Change,
    ) -> Result<blake3::Hash> {
        let note = self
            .reminder
            .as_ref()
            .map(|note| (&note.id, note.revision, note.digest.as_bytes()));
        digest(&(
            "web/managed-change/v1",
            &session.binding,
            &session.selected,
            &grant.instance,
            &grant.definition,
            grant.config_revision,
            grant.grant_revision,
            self.share,
            note,
            change,
            self.returned(),
        ))
    }

    /// What the host returned for the preview of this visit.
    fn returned(&self) -> impl serde::Serialize + '_ {
        (
            &self.offer,
            &self.right_offer,
            &self.settings_offer,
            self.activation.map(|hash| *hash.as_bytes()),
        )
    }

    fn new(grant: NonZeroU64, until: Instant) -> Self {
        Self {
            grant,
            share: None,
            writable: false,
            until,
            handles: vec![],
            memory_revision: None,
            plan_version: None,
            plain_plan: false,
            draft: None,
            activation: None,
            reminder: None,
            schedule_expiry: None,
            outreach: None,
            automation: None,
            access: None,
            shared: false,
            shared_at: None,
            offer: None,
            rights_at: None,
            right_offer: None,
            settings_offer: None,
            write_space: None,
            next: None,
            preview: None,
        }
    }

    fn read(&mut self, op: Op) -> Result<Read> {
        match op {
            Op::Learning {} => Ok(Read::Learn),
            Op::Memory {} => Ok(Read::Memory),
            Op::Planning {} => Ok(Read::Plan(0)),
            Op::GoalDraft {} => Ok(Read::Draft),
            Op::Scheduling { .. } => Ok(Read::Scheduling(0)),
            Op::Automation {} => Ok(Read::Automation(0)),
            Op::Outreach {} => Ok(Read::Outreach),
            Op::Search { query } => Ok(Read::Search(query, 0)),
            Op::Fact { handle } => match self.target(&handle)? {
                Target::Row(row) if self.access.is_some_and(|access| access.view) => {
                    Ok(Read::Record(row.clone()))
                }
                _ => Err(Failure::Page),
            },
            // All four continue a visit whose connection knows them.
            Op::Shared {} if self.shared => Ok(Read::Shared),
            Op::Rights {} if self.shared => Ok(Read::Rights(0)),
            Op::SpaceSettings {} if self.shared => Ok(Read::Settings),
            Op::SharedSpace { handle } if self.shared => match self.target(&handle)? {
                Target::Space(space) => Ok(Read::SharedSpace(space.clone())),
                _ => Err(Failure::Page),
            },
            Op::Shared {} | Op::SharedSpace { .. } | Op::Rights {} | Op::SpaceSettings {} => {
                Err(Failure::Page)
            }
            Op::More { cursor } => self
                .next
                .take()
                .filter(|(token, _)| token == &cursor)
                .map(|(_, action)| action)
                .ok_or(Failure::Page),
            _ => Err(Failure::Invalid),
        }
    }

    fn target(&self, handle: &str) -> Result<&Target> {
        self.handles
            .iter()
            .find(|(token, _)| token == handle)
            .map(|(_, item)| item)
            .ok_or(Failure::Page)
    }
}

impl Call {
    fn writes(&self) -> bool {
        match self {
            Self::Learn(action) => !matches!(action, Learn::List),
            Self::Memory(action) => action.writes(),
            Self::Plan(action) => action.writes(),
            Self::Schedule(action) => action.writes(),
            Self::Automation(action) => action.writes(),
            Self::Reach(action) => action.writes(),
        }
    }
}

fn digest(value: &impl serde::Serialize) -> Result<blake3::Hash> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Failure::Invalid)?);
    Ok(blake3::hash(&bytes))
}

#[cfg(test)]
mod recall_tests {
    use super::*;

    fn row(name: &str) -> Fact {
        Fact {
            space: "house".into(),
            fact: name.into(),
            project: false,
            revision: 3,
            updated: Timestamp::UNIX_EPOCH,
            can_save: true,
            read_revision: 5,
            inference_revision: Some(6),
            outreach_revision: None,
            inference: true,
            outreach: false,
        }
    }

    fn page(share: u64, rows: Vec<Fact>) -> Visit {
        let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
        visit.share = NonZeroU64::new(share);
        visit.handles = rows
            .into_iter()
            .map(|row| (format!("{share}-{}", row.fact), Target::Row(row)))
            .collect();
        visit
    }

    fn found(recall: &Recall, handles: &[&str]) -> Result<Option<usize>> {
        let handles: Vec<_> = handles.iter().map(|handle| (*handle).to_owned()).collect();
        let picked = recall.picked(&handles, Some(NonZeroU64::MIN))?;
        Ok(picked.map(|items| items.len()))
    }

    #[test]
    fn only_approved_private_facts_are_offered() -> Result<()> {
        let mut recall = Recall::default();
        let until = Instant::now() + BUDGET;
        let mut project = row("project");
        (project.project, project.inference) = (true, false);
        let mut private = row("private");
        (private.inference, private.inference_revision) = (false, None);
        assert!(!recall.offer(&page(1, vec![project, private]), until));
        assert!(!recall.offer(&page(0, vec![row("food")]), until));
        assert!(recall.offer(&page(1, vec![row("food"), row("tools")]), until));
        assert_eq!(found(&recall, &["1-tools", "1-food"])?, Some(2));
        for unknown in ["1-project", "1-private", "house:food"] {
            assert_eq!(found(&recall, &["1-food", unknown])?, None);
        }
        // Another grant ends the offer.
        let handles = ["1-food".to_owned()];
        assert!(recall.picked(&handles, None)?.is_none());
        let other = Some(NonZeroU64::MIN.saturating_add(1));
        assert!(recall.picked(&handles, other)?.is_none());
        Ok(())
    }

    #[test]
    fn a_new_sharing_revision_and_the_end_of_a_page_withdraw_its_facts() -> Result<()> {
        let mut recall = Recall::default();
        let until = Instant::now() + BUDGET;
        recall.offer(&page(1, vec![row("food")]), until);
        recall.offer(&page(2, vec![row("tools")]), until);
        assert_eq!(found(&recall, &["1-food"])?, None);
        assert_eq!(found(&recall, &["2-tools"])?, Some(1));
        recall.offer(&page(2, vec![row("late")]), Instant::now());
        assert_eq!(found(&recall, &["2-late"])?, None);
        Ok(())
    }

    #[test]
    fn a_message_names_each_of_at_most_eight_facts_once() -> Result<()> {
        let mut recall = Recall::default();
        let until = Instant::now() + BUDGET;
        for start in (0..320).step_by(16) {
            let rows = (start..start + 16).map(|index| row(&format!("f{index}")));
            recall.offer(&page(1, rows.collect()), until);
        }
        assert_eq!(recall.0.len(), MAX_OFFERED);
        assert_eq!(found(&recall, &["1-f63"])?, None);
        assert_eq!(found(&recall, &["1-f64"])?, Some(1));
        let names: Vec<_> = (100..109).map(|index| format!("1-f{index}")).collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        assert_eq!(found(&recall, &names[..8])?, Some(8));
        assert!(matches!(found(&recall, &names), Err(Failure::Invalid)));
        assert!(matches!(found(&recall, &[]), Err(Failure::Invalid)));
        assert!(matches!(
            found(&recall, &["1-f64", "1-f64"]),
            Err(Failure::Invalid)
        ));
        Ok(())
    }

    #[test]
    fn a_changed_or_missing_row_is_not_the_offered_one() {
        let mut recall = Recall::default();
        let until = Instant::now() + BUDGET;
        recall.offer(&page(1, vec![row("food")]), until);
        let item = &recall.0[0];
        assert!(item.current(&[row("foods"), row("food")]));
        assert!(!item.current(&[]));
        let mut newer = row("food");
        newer.revision = 4;
        let mut withdrawn = row("food");
        (withdrawn.inference, withdrawn.inference_revision) = (false, None);
        // Deleted and created again with the same revision number.
        let mut again = row("food");
        (again.updated, again.read_revision) = (Timestamp::MAX, 8);
        assert!(!item.current(&[newer, withdrawn, again]));
    }
}
