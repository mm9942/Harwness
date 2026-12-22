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
            interval_seconds: 3600,
            max_runs: 3,
            notify_changes: false,
        },
        due_at: began,
        timezone: "UTC".into(),
        expires_at: expires,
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
        }),
        began,
    )?;
    let mut state = State {
        notes,
        agenda,
        enrolled: vec![binding.clone()],
        sharing: Vec::new(),
        planning: Vec::new(),
        scheduling: Vec::new(),
        diagnosis: Default::default(),
    };
    let (answer, _) = project(&state, scope, &binding, expires)?;
    let handoff = answer.ok_or("missing handoff")?;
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
    assert!(
        project(&state, scope, &sibling, expires)?
            .0
            .ok_or("handoff")?
            .health
            .is_none()
    );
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
        project(&state, scope, &binding, expires)?
            .0
            .ok_or("handoff")?
            .health
            .is_none()
    );
    state.notes.apply(&id, 1, NoteChange::Delete, now)?;
    assert!(project(&state, scope, &binding, expires)?.0.is_none());
    Ok(())
}
