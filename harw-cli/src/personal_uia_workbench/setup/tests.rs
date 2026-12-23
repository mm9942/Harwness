use super::*;
use harw_knowledge::workbench::assistant::{AssistantScope, NoteChange, Notebook};
use harw_ops::workbench::agenda::{Agenda, Gap, Plan, SetupHealth};
use harw_types::{DeviceId, WorkId};
use jiff::SignedDuration;

#[test]
fn shared_health_requires_exact_live_source_device_and_latest_success()
-> Result<(), Box<dyn std::error::Error>> {
    let scope = ContentDigest::of(b"instance");
    let mut notes = Notebook::new(AssistantScope::from_catalog_digest(scope));
    let now = Timestamp::now();
    let began = now.checked_sub(SignedDuration::from_secs(4000))?;
    let expires = now.checked_add(SignedDuration::from_secs(14400))?;
    let source = ContentDigest::of(b"approved local receipt");
    let id = WorkId::try_from_str(&format!("setup-{source}"))?;
    let reference = notes
        .apply(
            &id,
            0,
            NoteChange::Create {
                author: Author::Setup { receipt: source },
                content: setup_content(source),
            },
            began,
        )?
        .note;
    let binding = Binding {
        device: DeviceId::try_from_str("enrolled")?,
        enrollment: 3,
        grant_revision: NonZeroU64::MIN,
        digest: ContentDigest::of(b"phone"),
    };
    let schedule = WorkId::try_from_str("health")?;
    let plan = Plan {
        id: schedule.clone(),
        source: reference,
        action: Action::SetupHealth {
            receipt: source,
            scope: None,
            interval_seconds: 3600,
            max_runs: 3,
            notify_changes: false,
        },
        due_at: began,
        timezone: "UTC".into(),
        expires_at: expires,
        recurrence: None,
        quiet_hours: None,
    };
    let mut agenda = Agenda::default();
    let approval = standing_approval(scope, &binding, &plan)?;
    agenda.register(plan, &notes, binding.clone(), approval, began, expires)?;
    let reservation = agenda
        .reserve(&schedule, &binding, &notes, began)?
        .ok_or("reservation")?;
    let configuration = ContentDigest::of(b"private host configuration");
    agenda.find_mut(&schedule).ok_or("schedule")?.finish(
        reservation,
        WorkId::try_from_str("one")?,
        began,
        Observation::Setup(SetupHealth {
            receipt: source,
            observed_at: began,
            local_configuration_valid: true,
            auth_file_private: false,
            local_storage_ready: true,
            configured_model_available: false,
            configured_uia_installed: true,
            configuration_revision: configuration,
            extended: None,
        }),
        began,
    )?;
    let authority = ContentDigest::of(b"exact enrollment and coordinator");
    let proposal = AssistantSetupProposal::SelectUia {
        reference: ContentDigest::of(b"reviewed change"),
        expires_at: Timestamp::from_second(now.as_second() + 60)?,
        replaces_selection: true,
        personal_context_on_next_start: false,
    };
    let mut state = State {
        notes,
        setup_proposal: Some(Pending {
            authority,
            source,
            enrollment: binding.digest,
            proposal: proposal.clone(),
        }),
        setup_steps: Vec::new(),
        agenda,
        enrolled: vec![binding.clone()],
        sharing: Vec::new(),
        planning: Vec::new(),
        scheduling: Vec::new(),
        diagnosis: Default::default(),
        watches: Vec::new(),
    };
    let (answer, until) = project(&state, scope, &binding, expires, authority)?;
    let handoff = answer.ok_or("missing handoff")?;
    assert!(handoff.proposal.as_ref() == Some(&proposal));
    assert_eq!(until, proposal.expires_at());
    let row = handoff.health.as_ref().ok_or("expected health")?;
    assert!(!row.auth_file_private && row.configured_uia_installed);
    let public = serde_json::to_string(&handoff)?;
    assert!(!public.contains(&source.to_string()));
    assert!(!public.contains(&configuration.to_string()));
    assert!(!public.contains("receipt") && !public.contains("enrolled"));
    let sibling = Binding {
        enrollment: 4,
        ..binding.clone()
    };
    let other = project(
        &state,
        scope,
        &sibling,
        expires,
        ContentDigest::of(b"another enrollment"),
    )?
    .0
    .ok_or("handoff")?;
    assert!(other.health.is_none() && other.proposal.is_none());
    let altered = project(
        &state,
        scope,
        &binding,
        expires,
        ContentDigest::of(b"another epoch"),
    )?
    .0
    .ok_or("handoff")?;
    assert!(altered.health.is_some() && altered.proposal.is_none());
    let latest = state
        .agenda
        .reserve(&schedule, &binding, &state.notes, now)?
        .ok_or("reservation")?;
    state.agenda.find_mut(&schedule).ok_or("schedule")?.finish(
        latest,
        WorkId::try_from_str("two")?,
        now,
        Observation::Unavailable(Gap::Interrupted),
        now,
    )?;
    assert!(
        project(&state, scope, &binding, expires, authority)?
            .0
            .ok_or("handoff")?
            .health
            .is_none()
    );
    state.notes.apply(&id, 1, NoteChange::Delete, now)?;
    assert!(
        project(&state, scope, &binding, expires, authority)?
            .0
            .is_none()
    );
    Ok(())
}
