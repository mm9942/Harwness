//! `/proactive` on the policy that the gateway really follows. This neither
//! needs a device nor the running gateway. It opens no topic or conversation.

use std::{fs::File, io, path::Path, sync::Arc};

use harw_home::ResolvedHomeContext;
use harw_ops::proactive::{
    AssistantContact, AssistantContactSave, AssistantContactStore, ContactMode, ContactPolicy,
    ContactScope, QuietHours,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
};
use jiff::Timestamp;

use super::{
    accepted, digest,
    policy::{Outbox, Quiet, Topic, Update, clock, minutes},
    policy_review,
    storage::{self, Transaction},
};
use crate::{
    personal_uia_lifecycle::hosted_here,
    personal_uia_provision::{INVALID_CONFIRMATION, STORE, lock_current_remote, open_private},
    personal_uia_workbench::setup::identity,
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

struct LocalPolicy;

/// Let `/proactive` show and change the assistant of the bound profile.
pub(crate) fn install_proactive() {
    harw_ops::proactive::install_assistant_policy(Arc::new(LocalPolicy));
}

impl AssistantContactStore for LocalPolicy {
    fn show(&self, profile: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String> {
        with_assistant(profile, |found| {
            let store = storage::read::<Outbox>(&found.instance, &found.record.instance)?;
            project(&store, &found.record, Timestamp::now())
        })
    }

    fn set(
        &self,
        profile: &ResolvedHomeContext,
        expected: u64,
        policy: ContactPolicy,
        confirmation: Option<&str>,
    ) -> Result<Option<AssistantContactSave>, String> {
        with_assistant(profile, |found| {
            let record = &found.record;
            let mut store = Transaction::<Outbox>::begin(&found.instance, &record.instance)?;
            if store.data.revision != expected {
                return Err(conflict());
            }
            let now = Timestamp::now();
            let change = replace(&mut store.data, record, policy, now)?;
            let review = policy_review(
                &profile.profile_name,
                identity(&found.remote)?,
                record,
                expected,
                &store.data,
            )?;
            let confirmed = accepted(confirmation, &review)?;
            if change == Change::None {
                return project(&store.data, record, now).map(AssistantContactSave::Applied);
            }
            store.data.advance()?;
            let contact = project(&store.data, record, now)?;
            if change == Change::Raises && !confirmed {
                return Ok(AssistantContactSave::Preview {
                    contact,
                    confirmation: review,
                });
            }
            store.save()?;
            Ok(AssistantContactSave::Applied(contact))
        })
    }

    /// Stopping needs no matching revision. It can only reduce contact.
    fn off(&self, profile: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String> {
        with_assistant(profile, |found| {
            let record = &found.record;
            let mut store = Transaction::<Outbox>::begin(&found.instance, &record.instance)?;
            let before = store.data.revision;
            store.data.change(Update::Mode(ContactMode::Off))?;
            if store.data.revision != before {
                store.save()?;
            }
            project(&store.data, record, Timestamp::now())
        })
    }
}

fn conflict() -> HostError {
    HostError::Denied("Die Kontaktregel hat sich geändert. Rufe zuerst /proactive show auf.".into())
}

struct Found {
    remote: File,
    record: PersonalUiaRecord,
    instance: File,
}

/// Run on the only assistant hosted here. Its record and the device policy
/// stay locked for the whole operation. None means there is no assistant.
fn with_assistant<T>(
    profile: &ResolvedHomeContext,
    operation: impl FnOnce(&Found) -> Result<T, HostError>,
) -> Result<Option<T>, String> {
    located(profile, operation).map_err(|error| error.to_string())
}

fn missing(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

fn located<T>(
    profile: &ResolvedHomeContext,
    operation: impl FnOnce(&Found) -> Result<T, HostError>,
) -> Result<Option<T>, HostError> {
    let remote_dir = profile.profile_dir.join(STATE_DIR_NAME).join("remote");
    let store = remote_dir.join(STORE);
    if missing(&remote_dir) || missing(&store) {
        return Ok(None);
    }
    let remote = open_private(&remote_dir)?;
    let state = open_private(&store)?;
    let catalog = PersonalUiaCatalog::from_directory(open_private(&store.join("catalog"))?)?;
    let index = load_profile(&remote)?;
    let mut hosted = Vec::new();
    for (key, slot) in index.entries() {
        if let Some(record) = catalog.read(key)?
            && record.is_active()
            && hosted_here(&profile.home, &record)
        {
            hosted.push((record, slot));
        }
    }
    if hosted.len() > 1 {
        return Err(HostError::Denied(
            "Mehrere Personal UIAs sind hier aktiv. Wähle eine mit „harw uia outreach --instance“."
                .into(),
        ));
    }
    let Some((record, slot)) = hosted.pop() else {
        return Ok(None);
    };
    if !missing(&remote_dir.join("private-writer-v1")) {
        return Err(HostError::Denied(
            "Der private Schreibbereich dieser Personal UIA ist belegt.".into(),
        ));
    }
    let instance = slot.open_root(&state, &record.instance)?;
    let _policy = lock_current_remote(&remote_dir, &remote).map_err(HostError::Storage)?;
    let found = Found {
        remote,
        record,
        instance,
    };
    catalog
        .with_exact_records(&[&found.record], || operation(&found))
        .map(Some)
}

/// Topics appear under their digest. The names stay in the private journal.
fn project(
    store: &Outbox,
    record: &PersonalUiaRecord,
    now: Timestamp,
) -> Result<AssistantContact, HostError> {
    let standing = store.standing.clone().unwrap_or_default();
    let mut allowed_topics = Vec::new();
    let mut muted_topics = Vec::new();
    for row in &standing.topics {
        let key = row.topic.key()?;
        if store.muted.contains(&key) {
            muted_topics.push(key.to_string());
        }
        allowed_topics.push(key.to_string());
    }
    Ok(AssistantContact {
        instance: record.instance.instance_id.as_str().to_owned(),
        revision: store.revision,
        policy: ContactPolicy {
            mode: store.mode(),
            research_initiative: standing.research_initiative,
            scope: Some(ContactScope {
                tenant: digest(&(
                    "harw.personal-uia.contact-tenant/v1",
                    &record.instance.scope,
                ))?
                .to_string(),
                assistant: digest(&record.instance)?.to_string(),
            }),
            allowed_topics,
            muted_topics,
            quiet_hours: standing.quiet.map(|quiet| QuietHours {
                start_minute: minutes(quiet.from),
                end_minute: minutes(quiet.until),
                timezone: quiet.zone,
            }),
            pause_until: store.paused_until.filter(|until| *until > now),
            min_interval_seconds: u32::from(standing.interval_hours) * 3600,
        },
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    None,
    Reduces,
    Raises,
}

/// Turn the stored policy into `next`. Nothing is saved here.
fn replace(
    store: &mut Outbox,
    record: &PersonalUiaRecord,
    next: ContactPolicy,
    now: Timestamp,
) -> Result<Change, HostError> {
    let shown = project(store, record, now)?.policy;
    if next.scope.is_some() && next.scope != shown.scope {
        return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
    }
    let hours = next.min_interval_seconds / 3600;
    let hours = u16::try_from(hours)
        .ok()
        .filter(|_| next.min_interval_seconds.is_multiple_of(3600))
        .ok_or_else(|| {
            HostError::Protocol("Der Mindestabstand muss volle Stunden betragen.".into())
        })?;
    if next
        .allowed_topics
        .iter()
        .any(|key| !shown.allowed_topics.contains(key))
    {
        return Err(HostError::Denied(
            "Neue Themen erlaubst du nach Prüfung mit „harw uia outreach … allow“.".into(),
        ));
    }
    if next
        .muted_topics
        .iter()
        .any(|key| !shown.allowed_topics.contains(key))
    {
        return Err(HostError::Denied(
            "Hier lassen sich nur angezeigte Themen stummschalten.".into(),
        ));
    }

    let quiet = next
        .quiet_hours
        .map(|quiet| {
            if quiet.start_minute >= 1440 || quiet.end_minute >= 1440 {
                return Err(HostError::Protocol(
                    "Ruhezeiten sind Minuten von 0 bis 1439.".into(),
                ));
            }
            Ok(Quiet {
                zone: quiet.timezone,
                from: clock(quiet.start_minute)?,
                until: clock(quiet.end_minute)?,
            })
        })
        .transpose()?;
    // Wider contact needs its quiet hours first. They can go only afterwards.
    let mut updates = vec![
        Update::Interval(hours),
        Update::Mode(next.mode),
        Update::Research(next.research_initiative),
    ];
    let position = if quiet.is_some() { 0 } else { updates.len() };
    updates.insert(position, Update::Quiet(quiet));
    let revision = store.revise(updates)?;
    let mut change = match (revision.changed, revision.raises) {
        (_, true) => Change::Raises,
        (true, false) => Change::Reduces,
        (false, false) => Change::None,
    };

    let topics: Vec<Topic> = store
        .standing
        .iter()
        .flat_map(|standing| standing.topics.iter().map(|row| row.topic.clone()))
        .collect();
    for topic in topics {
        let key = topic.key()?;
        let name = key.to_string();
        let mute = next.muted_topics.contains(&name);
        if mute && !store.muted.contains(&key) {
            store.mute(&topic)?;
            change = change.max(Change::Reduces);
        }
        if !next.allowed_topics.contains(&name) {
            // A withdrawn topic keeps its exclusion.
            store.disallow(&topic);
            change = change.max(Change::Reduces);
        } else if !mute && store.muted.remove(&key) {
            change = Change::Raises;
        }
    }

    if next.pause_until != shown.pause_until {
        match next.pause_until {
            Some(until) if until <= now => {
                return Err(HostError::Protocol(
                    "Die Pause muss in der Zukunft enden.".into(),
                ));
            }
            Some(until) if shown.pause_until.is_none_or(|old| old < until) => {
                store.pause(until);
                change = change.max(Change::Reduces);
            }
            earlier => {
                store.paused_until = earlier;
                change = Change::Raises;
            }
        }
    }
    if change != Change::None
        && let Some(standing) = &mut store.standing
    {
        standing.considered_at = None;
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::super::{
        policy::AllowedTopic,
        tests::{approved, fixture, timing},
    };
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_replacement_reduces_at_once_and_names_every_raise() -> TestResult {
        let now: Timestamp = "2026-05-01T10:00:00Z".parse()?;
        let (record, _) = fixture()?;
        let authorization = approved("sketch", now)?;
        let mut store = Outbox::default();
        store.issue(approved("garden", now)?, timing(now)?, now)?;
        store.allow(AllowedTopic {
            topic: authorization.topic.clone(),
            device: authorization.device.clone(),
            owner: authorization.owner,
        })?;
        let mut policy = project(&store, &record, now)?.policy;
        assert_eq!(policy.mode, ContactMode::FollowUps);
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::None);

        policy.mode = ContactMode::Personal;
        assert!(replace(&mut store, &record, policy.clone(), now).is_err());
        policy.quiet_hours = Some(QuietHours {
            timezone: "Europe/Berlin".into(),
            start_minute: 1320,
            end_minute: 480,
        });
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Raises);
        assert_eq!(store.mode(), ContactMode::Personal);

        policy.pause_until = Some(now.checked_add(SignedDuration::from_hours(5))?);
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Reduces);
        policy.pause_until = Some(now.checked_add(SignedDuration::from_hours(2))?);
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Raises);

        policy.muted_topics = policy.allowed_topics.clone();
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Reduces);
        policy.muted_topics.clear();
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Raises);

        policy.min_interval_seconds = 48 * 3600 + 1;
        assert!(replace(&mut store, &record, policy.clone(), now).is_err());
        policy.min_interval_seconds = 48 * 3600;
        let removed = std::mem::take(&mut policy.allowed_topics);
        assert!(replace(&mut store, &record, policy.clone(), now)? == Change::Reduces);
        assert!(
            project(&store, &record, now)?
                .policy
                .allowed_topics
                .is_empty()
        );
        policy.allowed_topics = removed;
        assert!(replace(&mut store, &record, policy, now).is_err());
        assert_eq!(store.events.len(), 1);
        Ok(())
    }
}
