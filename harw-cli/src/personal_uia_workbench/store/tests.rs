use std::{fs, os::unix::fs::PermissionsExt as _};

use harw_knowledge::workbench::assistant::{Author, NoteChange, NoteContent};
use harw_ops::workbench::agenda::{
    Observation, Plan, Recurrence, RecurrenceEnd, RecurrenceRule, Reservation, Run,
};

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn private_scope_reopens_authorized_notes_and_only_due_routing_is_visible() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    let scope = ContentDigest::of(b"instance A");
    let now = Timestamp::now();
    let due = now.checked_add(SignedDuration::from_secs(60))?;
    let expiry = due.checked_add(SignedDuration::from_secs(600))?;
    let device = DeviceId::try_from_str("device-a")?;
    let binding = Binding {
        device: device.clone(),
        enrollment: 1,
        grant_revision: std::num::NonZeroU64::MIN,
        digest: ContentDigest::of(b"credential"),
    };
    let id = WorkId::try_from_str("secret-note")?;
    let note = "private reminder with no plaintext copies";
    let mut store = Session::open(&dir, scope)?;
    assert!(Session::open(&dir, scope).is_err());
    let source = store
        .state
        .notes
        .apply(
            &id,
            0,
            NoteChange::Create {
                author: Author::Owner,
                content: NoteContent {
                    title: None,
                    text: note.into(),
                    tags: vec![],
                    checklist: vec![],
                },
            },
            now,
        )?
        .note;
    store.state.enrolled.push(binding.clone());
    store.state.agenda.register(
        Plan {
            id: WorkId::try_from_str("secret-alarm")?,
            source: source.clone(),
            action: Action::Reminder,
            due_at: due,
            expires_at: expiry,
            timezone: "UTC".into(),
            recurrence: None,
            quiet_hours: None,
        },
        &store.state.notes,
        binding,
        ContentDigest::of(b"approval"),
        now,
        expiry,
    )?;
    store.save(expiry)?;
    drop(store);
    assert!(due_devices(&dir, now)?.is_empty());
    assert_eq!(due_devices(&dir, due)?, vec![device]);
    let path = root.path().join(DATA);
    let sealed = fs::read(&path)?;
    for marker in [note, "secret-note", "secret-alarm"] {
        assert!(
            !sealed
                .windows(marker.len())
                .any(|part| part == marker.as_bytes())
        );
    }
    assert!(Session::open(&dir, ContentDigest::of(b"instance B")).is_err());
    let recovered = Session::open(&dir, scope)?;
    assert_eq!(
        recovered
            .state
            .notes
            .resolve(&source)
            .map(|value| value.text.as_str()),
        Some(note)
    );
    assert_eq!(recovered.state.agenda.entries.len(), 1);
    drop(recovered);
    let mut corrupt = sealed;
    let offset = corrupt
        .windows(8)
        .position(|part| part == b"device-a")
        .ok_or("missing route")?;
    corrupt[offset + 7] = b'b';
    fs::write(&path, corrupt)?;
    assert!(Session::open(&dir, scope).is_err());
    Ok(())
}

#[test]
fn storage_rejects_symlinked_locks_and_hardlinked_data() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    let scope = ContentDigest::of(b"instance A");
    Session::open(&dir, scope)?.save(Timestamp::MAX)?;
    fs::hard_link(root.path().join(DATA), root.path().join("alias"))?;
    assert!(Session::open(&dir, scope).is_err());
    fs::remove_file(root.path().join("alias"))?;
    fs::remove_file(root.path().join(LOCK))?;
    std::os::unix::fs::symlink(root.path().join(DATA), root.path().join(LOCK))?;
    assert!(Session::open(&dir, scope).is_err());
    Ok(())
}

fn private_root() -> Result<(tempfile::TempDir, File), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    Ok((root, dir))
}

fn enrolled(
    dir: &File,
    scope: ContentDigest,
    now: Timestamp,
) -> Result<(Session<'_>, Plan, Binding), Box<dyn std::error::Error>> {
    let mut store = Session::open(dir, scope)?;
    let binding = Binding {
        device: DeviceId::try_from_str("device-a")?,
        enrollment: 1,
        grant_revision: std::num::NonZeroU64::MIN,
        digest: ContentDigest::of(b"credential"),
    };
    let source = store
        .state
        .notes
        .apply(
            &WorkId::try_from_str("note")?,
            0,
            NoteChange::Create {
                author: Author::Owner,
                content: NoteContent {
                    title: None,
                    text: "water the plants".into(),
                    tags: vec![],
                    checklist: vec![],
                },
            },
            now,
        )?
        .note;
    store.state.enrolled.push(binding.clone());
    let due_at = now.checked_add(SignedDuration::from_secs(60))?;
    let plan = Plan {
        id: WorkId::try_from_str("new")?,
        source,
        action: Action::Reminder,
        due_at,
        timezone: "UTC".into(),
        expires_at: due_at.checked_add(SignedDuration::from_secs(600))?,
        recurrence: None,
        quiet_hours: None,
    };
    Ok((store, plan, binding))
}

/// A row due the given number of hours from now with a ten minute window.
fn row(
    template: &Plan,
    binding: &Binding,
    id: &str,
    now: Timestamp,
    hours: i64,
    status: Status,
) -> Result<Entry, Box<dyn std::error::Error>> {
    let due_at = now.checked_add(SignedDuration::from_secs(hours * 3600))?;
    Ok(Entry {
        plan: Plan {
            id: WorkId::try_from_str(id)?,
            due_at,
            expires_at: due_at.checked_add(SignedDuration::from_secs(600))?,
            ..template.clone()
        },
        binding: binding.clone(),
        approval: ContentDigest::of(id.as_bytes()),
        approved_at: due_at,
        revision: 1,
        status,
        next_due: status.active().then_some(due_at),
        reservation: None,
        runs: Vec::new(),
        anchor: None,
        detached: None,
        requests: Vec::new(),
    })
}

fn ran(mut entry: Entry, inbox: Notification) -> Entry {
    let due_at = entry.plan.due_at;
    entry.runs.push(Run {
        work_id: entry.plan.id.clone(),
        reservation: Reservation {
            due_at,
            reserved_at: due_at,
            revision: 1,
        },
        completed_at: due_at,
        observation: Observation::Reminder,
        compared_with: None,
        delta: None,
        inbox,
        occurrence: None,
        notice_at: None,
    });
    entry
}

#[test]
fn a_full_calendar_drops_only_the_oldest_settled_rows_and_their_grant_references() -> TestResult {
    let (_root, dir) = private_root()?;
    let scope = ContentDigest::of(b"instance A");
    let now = Timestamp::now();
    let (mut store, plan, binding) = enrolled(&dir, scope, now)?;
    let entry = |id: &str, hours, status| row(&plan, &binding, id, now, hours, status);
    let mut anniversary = ran(
        entry("birthday", -72, Status::Finished)?,
        Notification::Published,
    );
    anniversary.plan.action = Action::PersonaAnniversary {
        calendar_year: 2020,
        anchor: ContentDigest::of(b"anchor"),
        persona_revision: 1,
        quiet_from: "22:00".parse()?,
        quiet_until: "08:00".parse()?,
    };
    let mut health = entry("health", -72, Status::Finished)?;
    health.plan.expires_at = plan.expires_at;
    health.plan.action = Action::SetupHealth {
        receipt: ContentDigest::of(b"receipt"),
        scope: None,
        interval_seconds: 3600,
        max_runs: 2,
        notify_changes: false,
    };
    let protected = [
        "future", "recent", "pending", "birthday", "health", "fenced", "edited",
    ];
    store.state.agenda.entries = vec![
        entry("future", 2, Status::Cancelled)?,
        entry("recent", -47, Status::Expired)?,
        ran(
            entry("pending", -72, Status::Finished)?,
            Notification::Pending,
        ),
        anniversary,
        health,
        // The approval is dead, so not even its future due time counts.
        entry("revoked", 2, Status::Revoked)?,
        // Once due, a fenced job may have left its stopped trigger behind.
        entry("fenced", -2, Status::Revoked)?,
        entry("edited", -2, Status::SourceChanged)?,
    ];
    for index in 0..MAX_SCHEDULES {
        store.state.agenda.entries.push(ran(
            entry(&format!("old-{index:03}"), -72, Status::Finished)?,
            Notification::Published,
        ));
    }
    let share = std::num::NonZeroU64::new(2).ok_or("share revision")?;
    store.state.sharing.push(Sharing {
        binding: binding.clone(),
        revision: share,
        writable: false,
    });
    store
        .state
        .scheduling
        .push(super::super::scheduling::Grant {
            binding: binding.clone(),
            revision: std::num::NonZeroU64::new(3).ok_or("grant revision")?,
            config_revision: std::num::NonZeroU64::MIN,
            notebook_revision: share,
            reminders: ["old-000", "future", "old-127"]
                .into_iter()
                .map(WorkId::try_from_str)
                .collect::<Result<_, _>>()?,
            key: [7; 32],
            automation_reminders: false,
            automation_research: false,
            automation_thinking: false,
            watches: false,
        });
    store.revision = 3;

    store.state.make_room(1, now);
    let agenda = &store.state.agenda;
    assert_eq!(agenda.entries.len(), RETAINED_SCHEDULES - 1);
    for id in protected {
        assert!(agenda.find(&WorkId::try_from_str(id)?).is_some(), "{id}");
    }
    assert!(agenda.has_anniversary(2020));
    assert!(agenda.find(&WorkId::try_from_str("revoked")?).is_none());
    assert_eq!(
        agenda.entries.last().map(|row| row.plan.id.as_str()),
        Some("old-127")
    );
    assert_eq!(
        store.state.scheduling[0]
            .reminders
            .iter()
            .map(WorkId::as_str)
            .collect::<Vec<_>>(),
        ["future", "old-127"]
    );
    let expiry = plan.expires_at;
    assert!(store.state.agenda.register(
        plan,
        &store.state.notes,
        binding,
        ContentDigest::of(b"approval"),
        now,
        expiry,
    )?);
    store.save(expiry)?;
    drop(store);
    let reopened = Session::open(&dir, scope)?;
    assert_eq!(reopened.state.agenda.entries.len(), RETAINED_SCHEDULES);
    assert_eq!(reopened.state.scheduling[0].reminders.len(), 2);
    Ok(())
}

#[test]
fn room_is_made_only_at_a_limit_and_never_from_recent_rows() -> TestResult {
    let (_root, dir) = private_root()?;
    let now = Timestamp::now();
    let (mut store, plan, binding) = enrolled(&dir, ContentDigest::of(b"instance A"), now)?;
    let entry = |id: &str, hours, status| row(&plan, &binding, id, now, hours, status);
    store.state.agenda.entries = vec![
        entry("old", -72, Status::Finished)?,
        entry("missed", -72, Status::Scheduled)?,
    ];
    let before = store.state.agenda.entries.clone();
    store.state.make_room(1, now);
    assert_eq!(store.state.agenda.entries, before);

    store.state.agenda.entries = (0..MAX_SCHEDULES)
        .map(|index| entry(&format!("recent-{index:03}"), -47, Status::Finished))
        .collect::<Result<_, _>>()?;
    let before = store.state.agenda.entries.clone();
    store.state.make_room(1, now);
    assert_eq!(store.state.agenda.entries, before);
    assert!(
        store
            .state
            .agenda
            .register(
                plan.clone(),
                &store.state.notes,
                binding.clone(),
                ContentDigest::of(b"approval"),
                now,
                plan.expires_at,
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn expired_idle_rows_of_an_absent_device_release_their_active_slots() -> TestResult {
    let (_root, dir) = private_root()?;
    let now = Timestamp::now();
    let (mut store, plan, binding) = enrolled(&dir, ContentDigest::of(b"instance A"), now)?;
    let absent = Binding {
        device: DeviceId::try_from_str("device-b")?,
        ..binding.clone()
    };
    for index in 0..MAX_ACTIVE {
        store.state.agenda.entries.push(row(
            &plan,
            &absent,
            &format!("missed-{index:02}"),
            now,
            -2,
            Status::Scheduled,
        )?);
    }
    // A reserved job must be fenced first and a pending event published.
    let reserved = &mut store.state.agenda.entries[0];
    reserved.reservation = Some(Reservation {
        due_at: reserved.plan.due_at,
        reserved_at: reserved.plan.due_at,
        revision: 1,
    });
    let pending = ran(store.state.agenda.entries[1].clone(), Notification::Pending);
    store.state.agenda.entries[1] = pending;
    store.state.make_room(1, now);
    let entries = &store.state.agenda.entries;
    assert_eq!(entries.len(), MAX_ACTIVE);
    assert!(entries[0].reservation.is_some());
    assert!(entries[..2].iter().all(|row| row.status.active()));
    assert!(
        entries[2..]
            .iter()
            .all(|row| row.status == Status::Expired && row.wake().is_none())
    );
    let expiry = plan.expires_at;
    assert!(store.state.agenda.register(
        plan,
        &store.state.notes,
        binding,
        ContentDigest::of(b"approval"),
        now,
        expiry,
    )?);
    Ok(())
}

#[test]
fn a_recurring_reminder_reserves_one_small_receipt_per_planned_run() -> TestResult {
    let (_root, dir) = private_root()?;
    let now = Timestamp::now();
    let (mut store, plan, binding) = enrolled(&dir, ContentDigest::of(b"instance A"), now)?;
    let single = row(&plan, &binding, "single", now, 1, Status::Scheduled)?;
    let mut series = row(&plan, &binding, "series", now, 1, Status::Scheduled)?;
    series.plan.recurrence = Some(Recurrence {
        rule: RecurrenceRule::Daily {},
        wall_time: "09:00".parse()?,
        timezone: "UTC".into(),
        end: RecurrenceEnd::Count { runs: 5 },
        jitter_seconds: 0,
    });
    let mut stopped = series.clone();
    stopped.stop(Status::Cancelled);
    for (entry, reserved) in [
        (single, 4096),
        (series.clone(), 5 * 1024),
        (ran(series, Notification::Published), 4 * 1024),
        (stopped, 0),
    ] {
        store.state.agenda.entries = vec![entry];
        assert_eq!(store.state.remaining_space(), MAX_BODY - reserved);
    }
    Ok(())
}

// Reproduce the v1 routing check before opening the body. An old binary
// sees the original file, never a missing path on which it could start over.
fn legacy_read(dir: &File, scope: ContentDigest) -> Result<State, HostError> {
    let mut file = data(dir)?.ok_or_else(unavailable)?;
    let (header, prefix) = routing(&mut file)?;
    if header.version != 1 {
        return Err(unavailable());
    }
    let mut sealed = Vec::new();
    file.read_to_end(&mut sealed)?;
    let aad = serde_json::to_vec(&(
        "harw.personal-uia.notebook/v1",
        scope,
        ContentDigest::of(&prefix),
    ))
    .map_err(|_| unavailable())?;
    let body = custody::open(dir, PURPOSE, &aad, &sealed)?;
    serde_json::from_slice(&body).map_err(|_| unavailable())
}

#[test]
fn survey_upgrade_is_atomic_and_persists_after_the_last_withdrawal() -> TestResult {
    use super::super::scheduler::tests::{attach_survey, survey_fixture};
    use harw_knowledge::workbench::topic::{
        HypothesisStatus, HypothesisText, HypothesisUpdate, TopicChange, TopicContent,
    };

    let (root, dir) = private_root()?;
    let path = root.path().join(DATA);
    let scope = ContentDigest::of(b"scope");
    let now = Timestamp::now();
    let (mut notes, run) = survey_fixture(now)?;
    let legacy = WorkId::try_from_str("historical")?;
    let hypothesis = WorkId::try_from_str("cheap")?;
    let content = TopicContent {
        title: "Prior offers".into(),
        objective: "Compare prices".into(),
        questions: vec![],
        hypotheses: vec![HypothesisText {
            id: hypothesis.clone(),
            statement: "The first one is cheap".into(),
        }],
        baseline: None,
        gaps: vec![],
        next_review_at: None,
        stopping: vec![],
    };
    notes.change_topic(&legacy, 0, TopicChange::Save { content }, now)?;
    notes.propose_update(
        &legacy,
        1,
        HypothesisUpdate {
            hypothesis,
            status: HypothesisStatus::Supported,
            reason: "Two prices agree".into(),
            source_work: WorkId::try_from_str("shared-work")?,
        },
        now,
    )?;
    let before = notes.topics().get(&legacy).ok_or("legacy")?.clone();
    let mut session = Session::open(&dir, scope)?;
    session.state.notes = notes;
    session.save(Timestamp::MAX)?;
    drop(session);
    let previous = fs::read(&path)?;
    let old = legacy_read(&dir, scope)?;
    assert_eq!(old.notes.topics().get(&legacy), Some(&before));
    assert!(!serde_json::to_string(&old.notes)?.contains("\"surveys\""));

    let mut session = Session::open(&dir, scope)?;
    attach_survey(&mut session, "check", now, run.clone())?;
    assert!(session.save_guarded(Timestamp::MAX, None, || false).is_err());
    drop(session);
    assert_eq!(fs::read(&path)?, previous);

    let mut session = Session::open(&dir, scope)?;
    assert!(session.first_revision.is_none());
    let snapshot = Snapshot::capture(&dir)?;
    attach_survey(&mut session, "check", now, run)?;
    session.save(Timestamp::MAX)?;
    drop(session);
    assert!(snapshot.confirm(&dir).is_err());
    let upgraded = fs::read(&path)?;
    assert_eq!(routing(&mut data(&dir)?.ok_or("file")?)?.0.version, 2);
    assert!(legacy_read(&dir, scope).is_err());
    assert_eq!(fs::read(&path)?, upgraded);

    let mut session = Session::open(&dir, scope)?;
    assert_eq!(session.first_revision.map(NonZeroU64::get), Some(2));
    assert_eq!(session.survey_sources.len(), 1);
    session.state.agenda.entries[0].stop(Status::Revoked);
    session.save(Timestamp::MAX)?;
    drop(session);
    let session = Session::open(&dir, scope)?;
    assert_eq!(session.revision, 3);
    assert_eq!(session.first_revision.map(NonZeroU64::get), Some(2));
    assert!(session.survey_sources.is_empty());
    assert_eq!(session.state.notes.topics().get(&legacy), Some(&before));
    drop(session);
    assert!(legacy_read(&dir, scope).is_err());
    Ok(())
}

#[test]
fn survey_schema_rejects_downgrade_or_orphan_without_rewriting() -> TestResult {
    use super::super::scheduler::tests::{attach_survey, survey_fixture};

    let (root, dir) = private_root()?;
    let path = root.path().join(DATA);
    let scope = ContentDigest::of(b"scope");
    let now = Timestamp::now();
    let (notes, run) = survey_fixture(now)?;
    let mut session = Session::open(&dir, scope)?;
    session.state.notes = notes;
    attach_survey(&mut session, "check", now, run)?;
    session.save(Timestamp::MAX)?;
    drop(session);

    let mut file = data(&dir)?.ok_or("file")?;
    let (mut header, prefix) = routing(&mut file)?;
    let mut sealed = Vec::new();
    file.read_to_end(&mut sealed)?;
    assert!(custody::open(&dir, PURPOSE, &context(scope, LEGACY, &prefix)?, &sealed).is_err());
    let body = custody::open(&dir, PURPOSE, &context(scope, WITH_SURVEYS, &prefix)?, &sealed)?;
    let mut value: NotebookV2<State> = serde_json::from_slice(&body)?;
    let rejected = |header: &Header, bytes: &[u8]| -> TestResult {
        let prefix = serde_json::to_vec(header)?;
        let aad = context(scope, header.version, &prefix)?;
        let sealed = custody::seal(&dir, PURPOSE, &aad, bytes)?;
        let mut image = u32::try_from(prefix.len())?.to_be_bytes().to_vec();
        image.extend_from_slice(&prefix);
        image.extend_from_slice(&sealed);
        fs::write(&path, &image)?;
        assert!(Session::open(&dir, scope).is_err());
        assert_eq!(fs::read(&path)?, image);
        Ok(())
    };
    header.version = LEGACY;
    rejected(&header, &serde_json::to_vec(&value.state)?)?;
    header.version = WITH_SURVEYS;
    rejected(&header, &serde_json::to_vec(&value.state)?)?;
    value.first_revision = NonZeroU64::new(2).ok_or("revision")?;
    rejected(&header, &serde_json::to_vec(&value)?)?;
    value.first_revision = NonZeroU64::MIN;
    value.binding_count = 0;
    rejected(&header, &serde_json::to_vec(&value)?)?;
    value.binding_count = 1;
    let duplicate = value.state.agenda.entries[0].runs[0].clone();
    value.state.agenda.entries[0].runs.push(duplicate);
    rejected(&header, &serde_json::to_vec(&value)?)?;
    value.state.agenda.entries[0].runs.truncate(1);
    value.state.agenda.entries[0].stop(Status::Revoked);
    header.wake = value.state.wake();
    rejected(&header, &serde_json::to_vec(&value)?)?;
    Ok(())
}
