//! Device authority for remote scheduling is separate from sharing notes.
//! Replacing the underlying share revokes controls and the schedules it
//! authorized, and voids the website answers of the device. The base grant
//! only covers one-shot reminders. Recurring reminders, unattended research,
//! read-only watches and later reflections with overviews each need their own
//! enrollment on top of it. All four are off by default and none implies
//! another. A topic research needs two of them, the one for research and the
//! one for reflections, and ends with either.
use harw_ops::workbench::agenda::{Action, Binding, Entry, Status};
use harw_session_host::HostError;
use harw_types::WorkId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU64;
use zeroize::Zeroize;

use super::{
    Owner, Session, commands::confirmed, denied, digest, scheduler, store::State, unavailable,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Access {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Enrollment {
    /// Einmalige und wiederkehrende Erinnerungen anlegen, bearbeiten und fortsetzen.
    AutomationReminders,
    /// Unbeaufsichtigte Abrufe genau geprüfter öffentlicher HTTPS-Seiten.
    AutomationResearch,
    /// Spätere Überlegungen und regelmäßige Überblicke. Eine Themenrecherche braucht zusätzlich automation-research.
    AutomationThinking,
    /// Lesende Beobachtungen von Sitzungen, Projekten, Aufträgen und Zielen anlegen und entfernen.
    Watches,
}

impl Enrollment {
    fn enabled(self, grant: &Grant) -> bool {
        match self {
            Self::AutomationReminders => grant.automation_reminders,
            Self::AutomationResearch => grant.automation_research,
            Self::AutomationThinking => grant.automation_thinking,
            Self::Watches => grant.watches,
        }
    }

    /// Schedules that end with this right. One-shot reminders stay under the
    /// base grant, and a watch is no schedule.
    fn ends(self, row: &Entry) -> bool {
        match (self, &row.plan.action) {
            (Self::AutomationReminders, Action::Reminder) => row.plan.recurrence.is_some(),
            (Self::AutomationResearch, Action::Research { .. } | Action::Survey { .. }) => true,
            (
                Self::AutomationThinking,
                Action::Briefing { .. } | Action::Reflect { .. } | Action::Survey { .. },
            ) => true,
            _ => false,
        }
    }
}

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Gesondertes Automatisierungsrecht zusätzlich zur Grundfreigabe dieses Geräts.
    #[arg(long, value_enum)]
    enrollment: Option<Enrollment>,
    /// Ohne Auswahl nur den aktuellen Freigabestand anzeigen.
    #[arg(long, value_enum)]
    access: Option<Access>,
    /// Bestätigt genau die vorher geprüfte Gerätefreigabe.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) binding: Binding,
    pub(super) revision: NonZeroU64,
    pub(super) config_revision: NonZeroU64,
    pub(super) notebook_revision: NonZeroU64,
    /// Every schedule approved through this device grant. The name is part of
    /// the stored form, but the list also holds research while that is on.
    pub(super) reminders: Vec<WorkId>,
    pub(super) key: [u8; 32],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) automation_reminders: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) automation_research: bool,
    /// Reflections and overviews. A topic research also needs automation_research.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) automation_thinking: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) watches: bool,
}

impl Grant {
    /// A model change, a pause and a resume raise the revision of the instance
    /// and end no release. The binding already names the owner, the device and
    /// its grant. A release from a later revision than the record is refused.
    pub(super) fn covers(&self, config_revision: NonZeroU64) -> bool {
        self.config_revision <= config_revision
    }
}

/// Whether the device release behind this schedule no longer covers the instance.
pub(super) fn withdrawn(state: &State, id: &WorkId, config_revision: NonZeroU64) -> bool {
    state
        .scheduling
        .iter()
        .any(|grant| grant.reminders.contains(id) && !grant.covers(config_revision))
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

pub(super) fn valid(state: &State, revision: u64) -> bool {
    state.scheduling.len() <= state.sharing.len()
        && state.scheduling.iter().enumerate().all(|(index, grant)| {
            grant.revision.get() <= revision
                && grant.revision > grant.notebook_revision
                && grant.key != [0; 32]
                && !state.scheduling[..index]
                    .iter()
                    .any(|other| other.binding.device == grant.binding.device)
                && state.sharing.iter().any(|row| {
                    row.binding == grant.binding && row.revision == grant.notebook_revision
                })
                && grant.reminders.len() <= state.agenda.entries.len()
                && grant.reminders.iter().enumerate().all(|(position, id)| {
                    !grant.reminders[..position].contains(id)
                        && state.agenda.find(id).is_some_and(|row| {
                            row.binding == grant.binding
                                && match row.plan.action {
                                    Action::Reminder => true,
                                    Action::Research { .. } => grant.automation_research,
                                    Action::Briefing { .. } | Action::Reflect { .. } => {
                                        grant.automation_thinking
                                    }
                                    Action::Survey { .. } => {
                                        grant.automation_thinking && grant.automation_research
                                    }
                                    _ => false,
                                }
                        })
                })
        })
}

pub(super) fn withdraw(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
) -> Result<(), HostError> {
    if let Some(grant) = session
        .state
        .scheduling
        .iter()
        .find(|row| &row.binding == binding)
    {
        for id in &grant.reminders {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::Revoked)?;
            if row.status.active() || row.wake().is_some() || row.reservation.is_some() {
                scheduler::invalidate(owner, row, Status::Revoked)?;
            }
        }
    }
    end_right(&mut session.state, binding);
    Ok(())
}

/// Removes the grant of this device and what counts only with it. Answers of
/// the owner and of other devices stay. The caller ended the listed schedules
/// before and saves all of it at once.
fn end_right(state: &mut State, binding: &Binding) {
    // The progress of an ended topic research must not outlive it.
    state.agenda.settle_surveys();
    // A local research goes on, but asks the owner again about these websites.
    state.agenda.void_domain_answers(binding.digest);
    end_watches(state, binding);
    state.scheduling.retain(|row| &row.binding != binding);
}

/// Ends what this device created remotely. Watches of the local command stay.
fn end_watches(state: &mut State, binding: &Binding) {
    state
        .watches
        .retain(|watch| !watch.granted || &watch.binding != binding);
}

pub(super) fn manage(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    args: Args,
) -> Result<Value, HostError> {
    if let Some(enrollment) = args.enrollment {
        return enroll(owner, session, binding, enrollment, args);
    }
    let share = session
        .state
        .sharing
        .iter()
        .find(|row| &row.binding == binding)
        .map(|row| row.revision);
    let prior = session
        .state
        .scheduling
        .iter()
        .find(|row| &row.binding == binding);
    let current = prior.is_some_and(|grant| grant.covers(owner.record.config_revision));
    if args.access.is_none() && args.confirm.is_some() {
        return Err(denied(
            "Für die Bestätigung muss eine Änderung ausgewählt sein.",
        ));
    }
    if args.access.is_none()
        || (args.access == Some(Access::On) && current)
        || (args.access == Some(Access::Off) && prior.is_none())
    {
        return Ok(json!({
            "state":"unchanged","enabled":current,"sharing_revision":prior.map(|row|row.revision),
            "expires_at":owner.grant.expires_at,
        }));
    }
    let next = args.access.ok_or(HostError::Revoked)?;
    if next == Access::On && share.is_none() {
        return Err(denied(
            "Dieses Gerät zuerst mit share --access read oder edit freigeben.",
        ));
    }
    let revision = NonZeroU64::new(session.next_revision()?).ok_or(HostError::Revoked)?;
    let token = digest(&(
        "harw.personal-uia.scheduling.grant/v1",
        binding,
        owner.record,
        owner.epoch,
        prior.map(|grant| grant.revision),
        share,
        revision,
        next,
    ))?;
    if !confirmed(args.confirm.as_deref(), token)? {
        return Ok(json!({
            "state":"preview","device":binding.device,"access":next,
            "confirmation":token,"expires_at":owner.grant.expires_at,
            "revokes_previous_pending_reminders":prior.is_some(),
            "ends_watches_created_through_this_device":prior.is_some_and(|grant| grant.watches),
            "allowed":if next==Access::On {
                vec!["plain_owner_note_one_shot_to_same_device","snooze_reminder_later","pause","cancel"]
            } else {Vec::<&str>::new()},
            "active_or_publishing_job_controls":"local_operator_only",
            "model_access":false,"remote_research":false,"resume":false,"allow_other_recipients":false,
        }));
    }
    withdraw(owner, session, binding)?;
    if next == Access::On {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| unavailable())?;
        session.state.scheduling.push(Grant {
            binding: binding.clone(),
            revision,
            config_revision: owner.record.config_revision,
            notebook_revision: share.ok_or(HostError::Revoked)?,
            reminders: Vec::new(),
            key,
            automation_reminders: false,
            automation_research: false,
            automation_thinking: false,
            watches: false,
        });
        key.zeroize();
    }
    session.save_guarded(owner.grant.expires_at, None, || {
        owner.require_live(owner.grant.expires_at).is_ok()
    })?;
    Ok(json!({
        "state":"applied","enabled":next==Access::On,"sharing_revision":(next==Access::On).then_some(revision),
        "expires_at":owner.grant.expires_at,
    }))
}

/// Change one automation right of an existing base grant. The new revision
/// and key invalidate every review that was issued under the previous rights.
fn enroll(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    enrollment: Enrollment,
    args: Args,
) -> Result<Value, HostError> {
    if args.access.is_none() && args.confirm.is_some() {
        return Err(denied(
            "Für die Bestätigung muss eine Änderung ausgewählt sein.",
        ));
    }
    let grant = session
        .state
        .scheduling
        .iter()
        .find(|row| &row.binding == binding && row.covers(owner.record.config_revision))
        .ok_or_else(|| {
            denied("Dieses Gerät zuerst mit scheduling --access on für Termine freigeben.")
        })?;
    let answer = |state: &str, grant: &Grant| {
        json!({
            "state":state,"automation_reminders":grant.automation_reminders,
            "automation_research":grant.automation_research,
            "automation_thinking":grant.automation_thinking,"watches":grant.watches,
            "sharing_revision":grant.revision,
            "expires_at":owner.grant.expires_at,
        })
    };
    let Some(next) = args
        .access
        .filter(|next| (*next == Access::On) != enrollment.enabled(grant))
    else {
        return Ok(answer("unchanged", grant));
    };
    let ended = if next == Access::On {
        Vec::new()
    } else {
        grant
            .reminders
            .iter()
            .filter(|id| {
                session
                    .state
                    .agenda
                    .find(id)
                    .is_some_and(|row| enrollment.ends(row))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let ended_watches = session
        .state
        .watches
        .iter()
        .filter(|watch| {
            enrollment == Enrollment::Watches
                && next == Access::Off
                && watch.granted
                && &watch.binding == binding
        })
        .map(|watch| watch.id.clone())
        .collect::<Vec<_>>();
    let revision = NonZeroU64::new(session.next_revision()?).ok_or(HostError::Revoked)?;
    let token = digest(&(
        "harw.personal-uia.scheduling.enrollment/v1",
        binding,
        owner.record,
        owner.epoch,
        grant.revision,
        grant.notebook_revision,
        revision,
        enrollment,
        next,
    ))?;
    if !confirmed(args.confirm.as_deref(), token)? {
        let allowed = match (next, enrollment) {
            (Access::Off, _) => Vec::new(),
            (Access::On, Enrollment::AutomationReminders) => vec![
                "create_one_shot_and_recurring_reminders_from_plain_owner_notes",
                "edit_or_resume_reminders",
                "resume_paused_local_checks",
            ],
            (Access::On, Enrollment::AutomationResearch) => vec![
                "unattended_get_of_the_exact_reviewed_https_page",
                "edit_or_resume_research",
                "allow_or_refuse_websites_asked_for_by_a_topic_research",
            ],
            (Access::On, Enrollment::AutomationThinking) => vec![
                "create_reflections_and_recurring_overviews_from_plain_owner_notes",
                "create_topic_research_together_with_automation_research",
            ],
            (Access::On, Enrollment::Watches) => {
                vec!["create_and_remove_read_only_watches_reported_to_the_own_inbox"]
            }
        };
        let off_revokes = match enrollment {
            Enrollment::AutomationReminders => {
                "recurring_reminders_approved_through_this_device_grant"
            }
            Enrollment::AutomationResearch => {
                "research_and_topic_research_approved_through_this_device_grant"
            }
            Enrollment::AutomationThinking => {
                "reflections_overviews_and_topic_research_approved_through_this_device_grant"
            }
            Enrollment::Watches => "watches_created_through_this_device_grant",
        };
        return Ok(json!({
            "state":"preview","device":binding.device,"enrollment":enrollment,"access":next,
            "confirmation":token,"expires_at":owner.grant.expires_at,
            "allowed":allowed,
            "independent_of":match enrollment {
                Enrollment::AutomationReminders => json!(Enrollment::AutomationResearch),
                Enrollment::AutomationResearch => json!(Enrollment::AutomationReminders),
                // A topic research needs both this right and the one for research.
                Enrollment::AutomationThinking => {
                    json!([Enrollment::AutomationReminders, Enrollment::Watches])
                }
                Enrollment::Watches => {
                    json!([Enrollment::AutomationReminders, Enrollment::AutomationResearch])
                }
            },
            "switching_off_revokes":off_revokes,
            "revokes_now":ended.iter().chain(&ended_watches).collect::<Vec<_>>(),
            "each_change_requires_device_review":true,
            "model_access":matches!(enrollment, Enrollment::AutomationThinking),
            "allow_other_recipients":false,
        }));
    }
    for id in &ended {
        let row = session
            .state
            .agenda
            .find_mut(id)
            .ok_or(HostError::Revoked)?;
        if row.status.active() || row.wake().is_some() || row.reservation.is_some() {
            scheduler::invalidate(owner, row, Status::Revoked)?;
        }
    }
    session.state.agenda.settle_surveys();
    if !ended_watches.is_empty() {
        end_watches(&mut session.state, binding);
    }
    let grant = session
        .state
        .scheduling
        .iter_mut()
        .find(|row| &row.binding == binding)
        .ok_or(HostError::Revoked)?;
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| unavailable())?;
    grant.revision = revision;
    grant.key = key;
    key.zeroize();
    grant.reminders.retain(|id| !ended.contains(id));
    match enrollment {
        Enrollment::AutomationReminders => grant.automation_reminders = next == Access::On,
        Enrollment::AutomationResearch => grant.automation_research = next == Access::On,
        Enrollment::AutomationThinking => grant.automation_thinking = next == Access::On,
        Enrollment::Watches => grant.watches = next == Access::On,
    }
    let applied = answer("applied", grant);
    if matches!(enrollment, Enrollment::AutomationResearch) && next != Access::On {
        session.state.agenda.void_domain_answers(binding.digest);
    }
    session.save_guarded(owner.grant.expires_at, None, || {
        owner.require_live(owner.grant.expires_at).is_ok()
    })?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::super::{store::Sharing, watches::sample};
    use super::*;
    use harw_knowledge::workbench::assistant::{
        AssistantScope, Author, NoteChange, NoteContent, Notebook,
    };
    use harw_ops::workbench::agenda::{Agenda, Parked, Plan, Question, ResearchProgress};
    use harw_types::{ContentDigest, DeviceId};
    use jiff::{SignedDuration, Timestamp};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn binding() -> Result<Binding, Box<dyn std::error::Error>> {
        Ok(Binding {
            device: DeviceId::try_from_str("phone")?,
            enrollment: 1,
            grant_revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"phone"),
        })
    }

    fn grant() -> Result<Grant, Box<dyn std::error::Error>> {
        Ok(Grant {
            binding: binding()?,
            revision: NonZeroU64::new(3).ok_or("revision")?,
            config_revision: NonZeroU64::MIN,
            notebook_revision: NonZeroU64::new(2).ok_or("revision")?,
            reminders: Vec::new(),
            key: [7; 32],
            automation_reminders: false,
            automation_research: false,
            automation_thinking: false,
            watches: false,
        })
    }

    #[test]
    fn a_grant_without_enrollments_keeps_its_stored_bytes() -> TestResult {
        let stored = serde_json::to_string(&grant()?)?;
        assert!(!stored.contains("automation"));
        assert!(!stored.contains("watches"));
        let loaded: Grant = serde_json::from_str(&stored)?;
        assert!(!loaded.automation_reminders && !loaded.automation_research && !loaded.watches);
        assert_eq!(serde_json::to_string(&loaded)?, stored);
        let mut enrolled = grant()?;
        enrolled.automation_research = true;
        let loaded: Grant = serde_json::from_str(&serde_json::to_string(&enrolled)?)?;
        assert!(!loaded.automation_reminders && loaded.automation_research && !loaded.watches);
        let mut watching = grant()?;
        watching.watches = true;
        let loaded: Grant = serde_json::from_str(&serde_json::to_string(&watching)?)?;
        assert!(!loaded.automation_reminders && !loaded.automation_research && loaded.watches);
        let mut thinking = grant()?;
        thinking.automation_thinking = true;
        let loaded: Grant = serde_json::from_str(&serde_json::to_string(&thinking)?)?;
        assert!(loaded.automation_thinking && !loaded.automation_research && !loaded.watches);
        Ok(())
    }

    #[test]
    fn a_release_outlasts_later_revisions_and_never_an_earlier_one() -> TestResult {
        let revision = |value| NonZeroU64::new(value).ok_or("revision");
        let listed = WorkId::try_from_str("listed")?;
        let other = WorkId::try_from_str("other")?;
        let mut held = grant()?;
        held.reminders.push(listed.clone());
        assert!(held.covers(NonZeroU64::MIN) && held.covers(revision(3)?));
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let mut state = State {
            notes: Notebook::new(scope),
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda: Agenda::default(),
            enrolled: vec![binding()?],
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: vec![held],
            diagnosis: Default::default(),
            watches: Vec::new(),
        };
        // A pause and a resume are two revisions.
        assert!(!withdrawn(&state, &listed, revision(3)?));

        let held = state.scheduling.first_mut().ok_or("grant")?;
        held.config_revision = revision(3)?;
        assert!(!held.covers(revision(2)?) && held.covers(revision(3)?));
        assert!(withdrawn(&state, &listed, revision(2)?));
        // A local schedule has no release that could end.
        assert!(!withdrawn(&state, &other, revision(2)?));
        Ok(())
    }

    #[test]
    fn a_research_schedule_is_only_listed_with_its_own_right() -> TestResult {
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let now = Timestamp::now();
        let expires_at = now.checked_add(SignedDuration::from_hours(24))?;
        let mut notes = Notebook::new(scope);
        let source = notes
            .apply(
                &WorkId::try_from_str("news")?,
                0,
                NoteChange::Create {
                    author: Author::Owner,
                    content: NoteContent {
                        title: None,
                        text: "strike".into(),
                        tags: Vec::new(),
                        checklist: Vec::new(),
                    },
                },
                now,
            )?
            .note;
        let id = WorkId::try_from_str("watch")?;
        let mut agenda = Agenda::default();
        agenda.register(
            Plan {
                id: id.clone(),
                source,
                action: Action::Research {
                    url: "https://example.org/".into(),
                    term: "strike".into(),
                    source_turn: None,
                    interval_seconds: 3600,
                    max_runs: 2,
                    notify_changes: true,
                },
                due_at: now.checked_add(SignedDuration::from_hours(1))?,
                timezone: "UTC".into(),
                expires_at,
                recurrence: None,
                quiet_hours: None,
            },
            &notes,
            binding()?,
            ContentDigest::of(b"approval"),
            now,
            expires_at,
        )?;
        let mut listed = grant()?;
        listed.reminders.push(id);
        let mut state = State {
            notes,
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda,
            enrolled: vec![binding()?],
            sharing: vec![Sharing {
                binding: binding()?,
                revision: NonZeroU64::new(2).ok_or("revision")?,
                writable: false,
            }],
            planning: Vec::new(),
            scheduling: vec![listed],
            diagnosis: Default::default(),
            watches: Vec::new(),
        };
        assert!(!valid(&state, 3));
        let grant = state.scheduling.first_mut().ok_or("grant")?;
        grant.automation_reminders = true;
        grant.watches = true;
        assert!(!valid(&state, 3));
        let grant = state.scheduling.first_mut().ok_or("grant")?;
        grant.automation_research = true;
        assert!(valid(&state, 3));
        assert!(!valid(&state, 2));
        Ok(())
    }

    /// An approved schedule with this action.
    fn entry(action: Action) -> Result<Entry, Box<dyn std::error::Error>> {
        let now = Timestamp::now();
        let expires_at = now.checked_add(SignedDuration::from_hours(24))?;
        let create = NoteChange::Create {
            author: Author::Owner,
            content: NoteContent {
                title: None,
                text: "Which offer is best?".into(),
                tags: Vec::new(),
                checklist: Vec::new(),
            },
        };
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let source = Notebook::new(scope)
            .apply(&WorkId::try_from_str("note")?, 0, create, now)?
            .note;
        Ok(Entry {
            plan: Plan {
                id: WorkId::try_from_str("later")?,
                source,
                action,
                due_at: expires_at,
                timezone: "UTC".into(),
                expires_at,
                recurrence: None,
                quiet_hours: None,
            },
            binding: binding()?,
            approval: ContentDigest::of(b"approval"),
            approved_at: now,
            revision: 1,
            status: Status::Scheduled,
            next_due: Some(expires_at),
            reservation: None,
            runs: Vec::new(),
            anchor: None,
            detached: None,
            requests: Vec::new(),
        })
    }

    fn reflection() -> Action {
        Action::Reflect {
            about: Question::Note {},
            memories: Vec::new(),
            processor: ContentDigest::of(b"route"),
        }
    }

    fn overview() -> Action {
        Action::Briefing {
            processor: ContentDigest::of(b"route"),
        }
    }

    fn topic() -> Result<Action, Box<dyn std::error::Error>> {
        Ok(Action::Survey {
            topic: WorkId::try_from_str("offers")?,
            search_host: "search.example.org".into(),
            processor: ContentDigest::of(b"route"),
            only_changes: false,
            records: Vec::new(),
        })
    }

    #[test]
    fn thinking_and_topic_research_are_only_listed_with_their_rights() -> TestResult {
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        for (action, both) in [(reflection(), false), (overview(), false), (topic()?, true)] {
            let row = entry(action)?;
            let mut listed = grant()?;
            listed.reminders.push(row.plan.id.clone());
            let mut state = State {
                notes: Notebook::new(scope),
                setup_proposal: None,
                setup_steps: Vec::new(),
                agenda: Agenda::default(),
                enrolled: vec![binding()?],
                sharing: vec![Sharing {
                    binding: binding()?,
                    revision: NonZeroU64::new(2).ok_or("revision")?,
                    writable: false,
                }],
                planning: Vec::new(),
                scheduling: vec![listed],
                diagnosis: Default::default(),
                watches: Vec::new(),
            };
            state.agenda.entries.push(row);
            for (research, thinking, expected) in [
                (false, false, false),
                (true, false, false),
                (false, true, !both),
                (true, true, true),
            ] {
                let grant = state.scheduling.first_mut().ok_or("grant")?;
                grant.automation_reminders = true;
                grant.watches = true;
                grant.automation_research = research;
                grant.automation_thinking = thinking;
                assert_eq!(valid(&state, 3), expected);
            }
        }
        Ok(())
    }

    #[test]
    fn a_topic_research_ends_with_either_of_its_rights() -> TestResult {
        for (action, research) in [(reflection(), false), (overview(), false), (topic()?, true)] {
            let row = entry(action)?;
            assert!(Enrollment::AutomationThinking.ends(&row));
            assert_eq!(Enrollment::AutomationResearch.ends(&row), research);
            assert!(!Enrollment::AutomationReminders.ends(&row));
            assert!(!Enrollment::Watches.ends(&row));
        }
        assert!(!Enrollment::AutomationThinking.ends(&entry(Action::Reminder)?));
        Ok(())
    }

    #[test]
    fn switching_off_ends_only_what_this_device_created() -> TestResult {
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let own = sample("local")?;
        let mut remote = sample("remote")?;
        remote.granted = true;
        let mut other = sample("other")?;
        other.granted = true;
        other.binding.device = DeviceId::try_from_str("tablet")?;
        let binding = own.binding.clone();
        let mut state = State {
            notes: Notebook::new(scope),
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda: Agenda::default(),
            enrolled: vec![binding.clone(), other.binding.clone()],
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: Vec::new(),
            diagnosis: Default::default(),
            watches: vec![own, remote, other],
        };
        end_watches(&mut state, &binding);
        let left = state.watches.iter().map(|watch| watch.id.as_str());
        assert_eq!(left.collect::<Vec<_>>(), ["local", "other"]);
        Ok(())
    }

    #[test]
    fn a_withdrawn_right_voids_only_the_website_answers_of_its_device() -> TestResult {
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let now = Timestamp::now();
        let list = ContentDigest::of(b"no list");
        let phone = binding()?;
        let mut tablet = binding()?;
        tablet.device = DeviceId::try_from_str("tablet")?;
        tablet.digest = ContentDigest::of(b"tablet");
        // Set up with the local command, so no grant lists it.
        let row = entry(topic()?)?;
        let id = row.plan.id.clone();
        let mut progress = ResearchProgress::new(id.clone(), row.approval, now, now);
        let answers = [
            ("phone.example.org", Some(phone.digest)),
            ("tablet.example.org", Some(tablet.digest)),
            ("owner.example.org", None),
        ];
        progress.parked = Some(Parked {
            hosts: answers.iter().map(|(host, _)| (*host).to_owned()).collect(),
            decided: Vec::new(),
            message: "May I read this?".into(),
            notice: WorkId::try_from_str("notice")?,
            asked: true,
            created_at: now,
            until: now.checked_add(SignedDuration::from_hours(1))?,
        });
        let mut agenda = Agenda::default();
        agenda.entries.push(row);
        agenda.set_survey(progress)?;
        for (host, remote) in answers {
            agenda.decide_domain(&id, host, true, list, remote, now)?;
        }
        let mut held = grant()?;
        held.automation_research = true;
        let mut other = grant()?;
        other.binding = tablet.clone();
        other.automation_research = true;
        let mut state = State {
            notes: Notebook::new(scope),
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda,
            enrolled: vec![phone.clone(), tablet.clone()],
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: vec![held, other],
            diagnosis: Default::default(),
            watches: Vec::new(),
        };
        assert_eq!(state.agenda.domain_decisions(&id, list).count(), 3);

        end_right(&mut state, &phone);
        let left = state
            .agenda
            .domain_decisions(&id, list)
            .map(|row| row.host.as_str());
        assert_eq!(
            left.collect::<Vec<_>>(),
            ["tablet.example.org", "owner.example.org"]
        );
        // The research itself goes on, and the other device keeps its right.
        assert!(
            state
                .agenda
                .find(&id)
                .is_some_and(|row| row.status == Status::Scheduled)
        );
        assert!(
            state
                .scheduling
                .iter()
                .map(|grant| &grant.binding)
                .eq([&tablet])
        );
        Ok(())
    }
}
