//! Short, separately authorized owner reviews. Keep only the selected grant,
//! opaque references and exact versions between requests. A decision consumes
//! the full snapshot, even after an uncertain network or storage outcome.
mod changes;
mod projection;
mod recurring;
mod watch;
pub(super) use watch::InboxWatch;
#[cfg(test)]
mod tests;

use std::num::NonZeroU64;

use harw_protocol::uia::{
    AssistantAutomationAction as Automate, AssistantAutomationReply as Automations,
    AssistantAutomationRow, AssistantLearningAction as Learn, AssistantLearningReply as Learned,
    AssistantLearningResult as Decision, AssistantMemoryAccess as Access,
    AssistantMemoryAction as Memory, AssistantMemoryReply as Remembered,
    AssistantMemoryResult as Facts, AssistantMemoryRight as Right, AssistantMemoryRow as Fact,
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
use harw_web::assistant::{
    ManagedChange as Change, ManagementCommand as Op, MemoryRight, SharedPurpose, SharedRight,
};
use jiff::Timestamp;
use zeroize::Zeroizing;

use super::*;

const BUDGET: Duration = Duration::from_secs(90);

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
    write_space: Option<String>,
    next: Option<(String, Read)>,
    preview: Option<Proposal>,
}

enum Target {
    Proposal(String),
    Source(Source),
    Row(Fact),
    Record(Fact),
    Goal(EditTarget),
    Task(EditTarget),
    Schedule { row: Row, busy: bool },
    Automation(AssistantAutomationRow),
    Contact(Contact),
    Space(String),
    Recipient(Recipient),
    Share { space: String, row: Share },
}

struct EditTarget {
    id: String,
    revision: u64,
    edit: bool,
    block: bool,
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
    Scheduling(u16),
    Automation(u16),
    Outreach,
    Shared,
    SharedSpace(String),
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
                        | Call::Memory(Memory::Shared {
                            action: Shared::Preview { .. }
                        })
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
                    Read::Plan(offset) => Call::Plan(Plan::Inspect { offset: *offset }),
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
            Call::Plan(action) => self
                .client
                .planning_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Plan),
            Call::Schedule(action) => self
                .client
                .scheduling_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Schedule),
            Call::Automation(action) => self
                .client
                .automation_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Automation),
            Call::Reach(action) => self
                .client
                .outreach_if_current(selected, visit.grant, visit.share, action, current)
                .await
                .map(Answer::Reach),
        };
        let answer = match result {
            Ok(reply) => reply,
            Err(error) => {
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
        let mut until = lease.min(grant_deadline(start, checked, expires)?);
        if let Some(note) = &visit.reminder {
            until = until.min(note.until);
        }
        if until <= Instant::now() {
            return Err(Failure::Page);
        }
        if let Some((mut proposal, summary, change)) = approve {
            let answer = match answer {
                Answer::Memory(reply, _) => {
                    let (effect, summary) = visit.share_effect(reply.result)?;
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
        self.management.0 = Some(visit);
        Ok(data)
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
            &self.offer,
        ))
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
            reminder: None,
            schedule_expiry: None,
            outreach: None,
            automation: None,
            access: None,
            shared: false,
            shared_at: None,
            offer: None,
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
            // Both continue a visit whose connection knows shared memory.
            Op::Shared {} if self.shared => Ok(Read::Shared),
            Op::SharedSpace { handle } if self.shared => match self.target(&handle)? {
                Target::Space(space) => Ok(Read::SharedSpace(space.clone())),
                _ => Err(Failure::Page),
            },
            Op::Shared {} | Op::SharedSpace { .. } => Err(Failure::Page),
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
