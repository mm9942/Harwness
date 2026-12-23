//! What a retired assistant still holds in hosted memory and how it ends. Both
//! functions only read or narrow. Every record stays, whoever wrote it. The
//! caller holds membership, epoch and catalog. A store which cannot be read is
//! an error, never empty.

use std::path::PathBuf;

use harw_protocol::uia::AssistantInstanceId;
use harw_session_host::uia_grants::UNTIL_REVOKED;

use super::*;
use crate::personal_uia_provision::open_private;

/// One right in the assistant's own store or in the owner's shared store. No
/// row names a space or a fact.
pub(crate) struct Held {
    pub(crate) kind: &'static str,
    pub(crate) id: String,
    pub(crate) revision: u64,
    pub(crate) expires_at: Timestamp,
}

/// Everything `record` still holds, also after its end. `names` are all names
/// in the instance directory of the target.
pub(crate) fn held(
    target: &Target,
    record: &PersonalUiaRecord,
    names: &[String],
) -> Result<Vec<Held>, HostError> {
    let stores = stores(target, record)?;
    require_own(&stores[0].1, names)?;
    let mut found = Vec::new();
    for (path, namespace) in &stores {
        found.extend(listed(&open_private(path)?, namespace, record)?);
    }
    Ok(found)
}

/// Ends all of it. Repeating this after an interruption is harmless.
pub(crate) fn take_back(target: &Target, record: &PersonalUiaRecord) -> Result<(), HostError> {
    for (path, namespace) in &stores(target, record)? {
        let directory = open_private(path)?;
        withdraw(&directory, namespace, record, || {
            shared::require_root(path, &directory)
        })?;
    }
    Ok(())
}

/// The assistant's own store and the one of all assistants of the owner.
fn stores(
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<[(PathBuf, Namespace); 2], HostError> {
    let member = target.member();
    Ok([
        (
            target.instance_dir(),
            Namespace::new(record, member, Mode::Hosted)?,
        ),
        (
            target.remote_dir().to_path_buf(),
            Namespace::shared(record, member)?,
        ),
    ])
}

/// The directory of one assistant holds only its own hosted store. Another one
/// cannot be attributed and is therefore not readable.
fn require_own(own: &Namespace, names: &[String]) -> Result<(), HostError> {
    let expected = store::Store::directory_name(own);
    if names
        .iter()
        .any(|name| name.starts_with("memory-spaces-") && *name != expected)
    {
        return Err(unavailable());
    }
    Ok(())
}

fn row(kind: &'static str, id: &str, revision: NonZeroU64, expires_at: Timestamp) -> Held {
    Held {
        kind,
        id: id.to_owned(),
        revision: revision.get(),
        expires_at,
    }
}

/// The shared store belongs to one owner, where an instance ID is unique.
fn rows(state: &State, id: &AssistantInstanceId) -> Vec<Held> {
    let grants = state
        .grants
        .iter()
        .map(|(key, grant)| row("memory_grant", key, grant.revision, grant.expires_at));
    let devices = state.clients.values().map(|client| {
        let (device, revision, end) = client.held();
        row("memory_device", device.as_str(), revision, end)
    });
    let releases = state
        .remote
        .releases()
        .map(|(key, revision, end)| row("memory_release", key, revision, end));
    let shared = state
        .instance_grants
        .iter()
        .filter(|(_, grant)| grant.instance == *id)
        .map(|(key, grant)| {
            let end = grant.expires_at.unwrap_or(UNTIL_REVOKED);
            row("shared_memory_grant", key, grant.revision, end)
        });
    grants
        .chain(devices)
        .chain(releases)
        .chain(shared)
        .collect()
}

/// The current state under a shared lock. Creates and changes nothing.
fn current(directory: &File, namespace: &Namespace) -> Result<State, HostError> {
    let mut store = store::Store::open(directory, namespace, false)?;
    let state = store.read()?;
    store.current()?;
    Ok(state)
}

fn listed(
    directory: &File,
    namespace: &Namespace,
    record: &PersonalUiaRecord,
) -> Result<Vec<Held>, HostError> {
    let state = current(directory, namespace)?;
    Ok(rows(&state, &record.instance.instance_id))
}

fn withdraw(
    directory: &File,
    namespace: &Namespace,
    record: &PersonalUiaRecord,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<(), HostError> {
    // Nothing was ever stored, so no store is created here.
    if current(directory, namespace)?.revision == 0 {
        return Ok(());
    }
    // The exclusive read also completes an interrupted commit. Without it, an
    // older snapshot with the same rights could still be accepted later.
    let mut store = store::Store::existing(directory, namespace, true)?;
    let mut state = store.read()?;
    let id = &record.instance.instance_id;
    if rows(&state, id).is_empty() {
        return store.current();
    }
    state
        .instance_grants
        .retain(|_, grant| grant.instance != *id);
    if !namespace.shared {
        state.grants.clear();
        state.clients.clear();
        state.candidates.clear();
        state.saved.clear();
        state.remote.end_releases();
    }
    if !state.make_room(1, true) {
        return Err(HostError::Busy("Belegspeicher voll.".into()));
    }
    let next = state
        .revision
        .checked_add(1)
        .and_then(NonZeroU64::new)
        .ok_or_else(unavailable)?;
    let request = digest(&("uia-space-ending/v1", namespace, &record.instance, next))?;
    state.revision = next.get();
    state.previous = store.head();
    state.receipts.insert(
        request.to_string(),
        model::Receipt {
            request,
            confirmation: request.to_string(),
            revision: next,
            record_revision: None,
        },
    );
    store.commit(&state, Timestamp::MAX, recheck)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        super::{
            model::{InstancePurpose, InstanceRight},
            shared::{Access, Command, tests::Rig},
            tests::{Fixture, write},
        },
        *,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn kinds(rows: &[Held]) -> Vec<&'static str> {
        rows.iter().map(|row| row.kind).collect()
    }

    /// One written record, its write right and the enrollment of the device.
    fn filled() -> TestResult<Fixture> {
        let f = Fixture::new(Mode::Hosted)?;
        f.create("a")?;
        f.select(&["a"], "a", 0)?;
        f.allow("write-a", Right::Write, "a")?;
        f.change(
            "save-a",
            write("a", 0, None),
            Some("The heating is off in May."),
        )?;
        let share = clients::Command::Share {
            spaces: vec!["a".into()],
            project_records: vec![],
            expires_at: None,
            view: false,
            save: false,
            forget: false,
            select: false,
            revoke: false,
            manage_shared: false,
            grant: false,
        };
        f.change("share-a", Action::Clients(share), None)?;
        Ok(f)
    }

    #[test]
    fn a_retirement_ends_rights_in_both_stores_and_keeps_every_record() -> TestResult {
        let rig = Rig::new(filled()?)?;
        let first = &rig.first;
        let second = AssistantInstanceId::parse("second-uia")?;
        let space = String::from("family");
        let create = Command::Create {
            space: space.clone(),
        };
        rig.change(first, "create", create, None)?;
        for (id, assistant) in [
            ("one", first.instance.instance_id.clone()),
            ("two", second.clone()),
        ] {
            let access = Access {
                space: space.clone(),
                assistant,
                right: InstanceRight::Write,
                purpose: InstancePurpose::Conversation,
            };
            let grant = Command::Grant {
                access,
                expires_at: None,
            };
            rig.change(first, id, grant, None)?;
        }
        let own = rig.f.context(false);
        let family = rig.context(first);
        let own_kinds: &[&str] = &["memory_grant", "memory_device"];
        let family_kinds: &[&str] = &["shared_memory_grant"];
        for (directory, namespace, expected) in [
            (own.instance, rig.f.namespace()?, own_kinds),
            (family.instance, rig.namespace()?, family_kinds),
        ] {
            let found = listed(directory, &namespace, first)?;
            assert_eq!(kinds(&found), expected);
            if namespace.shared {
                assert_eq!(found[0].expires_at, UNTIL_REVOKED);
            }
            for _ in 0..2 {
                withdraw(directory, &namespace, first, || Ok(()))?;
                assert!(listed(directory, &namespace, first)?.is_empty());
            }
        }
        let kept = rig.f.state()?;
        assert!(kept.spaces["a"].records["label"].value.is_some());
        let state = rig.state()?;
        assert!(state.spaces.contains_key("family"));
        let left: Vec<_> = state.instance_grants.values().collect();
        assert_eq!(left.len(), 1);
        assert!(left[0].instance == second);
        Ok(())
    }

    #[test]
    fn a_repeat_after_an_interruption_fences_the_older_snapshot() -> TestResult {
        let f = filled()?;
        let context = f.context(false);
        let namespace = f.namespace()?;
        let end = || withdraw(context.instance, &namespace, context.record(), || Ok(()));
        let floor = context.home.join(format!(".memory-floor-{}", namespace.id));
        let data = context
            .home
            .join(store::Store::directory_name(&namespace))
            .join("state.v1");
        let before = (fs::read(&floor)?, fs::read(&data)?);
        end()?;
        // As if the run had stopped between the new snapshot and its mark.
        fs::write(&floor, &before.0)?;
        end()?;
        assert!(listed(context.instance, &namespace, context.record())?.is_empty());
        fs::write(&data, &before.1)?;
        assert!(listed(context.instance, &namespace, context.record()).is_err());
        assert!(end().is_err());
        Ok(())
    }

    #[test]
    fn nothing_held_creates_no_store_and_a_foreign_one_is_never_empty() -> TestResult {
        let f = Fixture::new(Mode::Hosted)?;
        let context = f.context(false);
        let namespace = f.namespace()?;
        assert!(listed(context.instance, &namespace, context.record())?.is_empty());
        withdraw(context.instance, &namespace, context.record(), || Ok(()))?;
        assert!(store::Store::existing(context.instance, &namespace, false).is_err());
        require_own(&namespace, &[store::Store::directory_name(&namespace)])?;
        assert!(require_own(&namespace, &["memory-spaces-foreign".to_owned()]).is_err());
        Ok(())
    }

    #[test]
    fn a_store_in_use_is_an_error() -> TestResult {
        let f = filled()?;
        let context = f.context(false);
        let namespace = f.namespace()?;
        let busy = store::Store::existing(context.instance, &namespace, true)?;
        assert!(listed(context.instance, &namespace, context.record()).is_err());
        assert!(withdraw(context.instance, &namespace, context.record(), || Ok(())).is_err());
        drop(busy);
        let found = listed(context.instance, &namespace, context.record())?;
        assert_eq!(found.len(), 2);
        Ok(())
    }
}
