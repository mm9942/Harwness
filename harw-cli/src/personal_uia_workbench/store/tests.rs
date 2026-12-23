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
