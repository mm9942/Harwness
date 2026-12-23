//! The sealed store and what turns, work and reflection read from it.

use std::path::PathBuf;

use harw_protocol::uia::{AssistantChatToolClass, AssistantInstanceId, AssistantModelChoice};
use harw_types::ContentDigest;

use super::{
    storage::{FILE, Mark, Writer},
    *,
};
use crate::personal_uia_policy::tests::{TestResult, instance};

struct Fixture {
    _root: tempfile::TempDir,
    path: PathBuf,
    directory: File,
    record: PersonalUiaRecord,
}

fn fixture() -> TestResult<Fixture> {
    let (root, remote, record) = instance()?;
    let path = remote.join(STORE);
    Ok(Fixture {
        _root: root,
        directory: open_private(&path)?,
        path,
        record,
    })
}

fn mark(revision: u64) -> Mark {
    Mark {
        id: ContentDigest::of(&revision.to_le_bytes()),
        content: ContentDigest::of(b"content"),
        revision,
        receipt: ContentDigest::of(b"receipt"),
    }
}

fn model(name: &str) -> AssistantChatRoute {
    AssistantChatRoute::Model {
        choice: AssistantModelChoice {
            provider: "menu-provider".into(),
            model: name.into(),
            effort: None,
        },
    }
}

impl Fixture {
    fn store(&self, change: impl FnOnce(&mut Settings)) -> TestResult {
        let writer = Writer::begin(&self.directory, &self.record.instance)?;
        let mut next = writer.read()?;
        change(&mut next);
        let revision = next.revision + 1;
        writer.save(&next.commit(mark(revision)), || true)?;
        Ok(())
    }

    fn entries(&self) -> TestResult<usize> {
        Ok(std::fs::read_dir(&self.path)?.count())
    }
}

#[test]
fn without_a_file_the_defaults_hold_and_nothing_is_created() -> TestResult {
    let fixture = fixture()?;
    let before = fixture.entries()?;
    let settings = current(&fixture.directory, &fixture.record)?;
    assert_eq!(settings.revision, 0);
    assert!(settings == Settings::default());
    assert_eq!(
        turn_defaults(&fixture.directory, &fixture.record)?,
        TurnDefaults::default()
    );
    assert!(worker_route(&fixture.directory, &fixture.record)?.is_none());
    assert_eq!(fixture.entries()?, before);
    Ok(())
}

#[test]
fn settings_last_and_belong_to_one_instance() -> TestResult {
    let fixture = fixture()?;
    fixture.store(|next| {
        next.default_purpose = Some(AssistantTurnPurpose::Plan);
        next.restriction = Some(AssistantTurnRestriction::NoTools);
        next.worker = model("worker");
    })?;
    let defaults = turn_defaults(&fixture.directory, &fixture.record)?;
    assert_eq!(defaults.purpose, Some(AssistantTurnPurpose::Plan));
    assert_eq!(
        defaults.restriction,
        Some(AssistantTurnRestriction::NoTools)
    );
    let route = worker_route(&fixture.directory, &fixture.record)?.ok_or("no route")?;
    assert_eq!(route.model.as_str(), "worker");
    let stored = std::fs::read(fixture.path.join(FILE))?;
    assert!(!String::from_utf8_lossy(&stored).contains("menu-provider"));

    let mut foreign = fixture.record.clone();
    foreign.instance.instance_id =
        AssistantInstanceId::parse("other").map_err(|_| "other instance")?;
    assert!(current(&fixture.directory, &foreign).is_err());
    Ok(())
}

#[test]
fn a_damaged_file_is_an_error_and_never_the_defaults() -> TestResult {
    let fixture = fixture()?;
    fixture.store(|next| next.restriction = Some(AssistantTurnRestriction::ReadOnly))?;
    let file = fixture.path.join(FILE);
    let sealed = std::fs::read(&file)?;
    let mut record: harw_secrets::SecretRecord = serde_json::from_slice(&sealed)?;
    record.ciphertext[0] ^= 1;
    let tampered = serde_json::to_vec(&record)?;
    for wrong in [tampered.as_slice(), b"{}", b""] {
        std::fs::write(&file, wrong)?;
        assert!(current(&fixture.directory, &fixture.record).is_err());
        assert!(turn_defaults(&fixture.directory, &fixture.record).is_err());
        assert!(worker_route(&fixture.directory, &fixture.record).is_err());
        assert!(fixture.store(|_| {}).is_err());
    }
    std::fs::write(&file, sealed)?;
    assert!(current(&fixture.directory, &fixture.record).is_ok());
    Ok(())
}

#[test]
fn settings_of_an_earlier_build_stay_readable() -> TestResult {
    let fixture = fixture()?;
    fixture.store(|next| next.restriction = Some(AssistantTurnRestriction::NoTools))?;
    let settings = current(&fixture.directory, &fixture.record)?;
    let earlier = |withdrawal: Option<Mark>| -> TestResult<Settings> {
        let mut file = serde_json::to_value(&settings)?;
        let fields = file.as_object_mut().ok_or("no object")?;
        fields.remove("withdrawals").ok_or("no withdrawals")?;
        fields.insert("withdrawal".into(), serde_json::to_value(withdrawal)?);
        Ok(serde_json::from_slice(&serde_json::to_vec(&file)?)?)
    };
    assert!(earlier(None)? == settings);

    let pending = earlier(Some(mark(2)))?;
    assert!(pending.interrupted(mark(2).id).is_some());
    let writer = Writer::begin(&fixture.directory, &fixture.record.instance)?;
    writer.save(&pending, || true)?;
    assert!(writer.read()? == pending);
    assert_eq!(pending.restriction, settings.restriction);
    Ok(())
}

#[test]
fn tools_stay_enabled_until_withdrawn() -> TestResult {
    use AssistantChatToolClass as T;
    let fixture = fixture()?;
    fixture.store(|_| {})?;
    let earlier = current(&fixture.directory, &fixture.record)?;
    // A file without the field is what an earlier build wrote.
    let stored = serde_json::to_value(&earlier)?;
    assert!(stored.get("tools").is_none());
    for class in [
        T::Status,
        T::Sessions,
        T::Web,
        T::Work,
        T::Proposals,
        T::HostFiles,
        T::HostCommands,
    ] {
        assert!(!earlier.allows_tool(class));
    }

    fixture.store(|next| next.tools = vec![T::Status, T::Web])?;
    for _ in 0..2 {
        let settings = current(&fixture.directory, &fixture.record)?;
        assert!(settings.allows_tool(T::Web) && !settings.allows_tool(T::Work));
        fixture.store(|_| {})?;
    }
    fixture.store(|next| next.tools.retain(|class| *class != T::Web))?;
    let settings = current(&fixture.directory, &fixture.record)?;
    assert!(settings.allows_tool(T::Status) && !settings.allows_tool(T::Web));

    assert!(
        fixture
            .store(|next| next.tools = vec![T::Web, T::Web])
            .is_err()
    );
    fixture.store(|next| next.tools = vec![T::Proposals])?;
    let settings = current(&fixture.directory, &fixture.record)?;
    assert!(settings.allows_tool(T::Proposals) && !settings.allows_tool(T::Status));
    // The two classes of the hosts are independent of each other.
    fixture.store(|next| next.tools = vec![T::HostFiles])?;
    let settings = current(&fixture.directory, &fixture.record)?;
    assert!(settings.allows_tool(T::HostFiles) && !settings.allows_tool(T::HostCommands));
    Ok(())
}

#[test]
fn defaults_are_read_from_the_mounted_directory() -> TestResult {
    let fixture = fixture()?;
    let remote = fixture.path.parent().ok_or("no remote directory")?;
    fixture.store(|next| {
        next.default_purpose = Some(AssistantTurnPurpose::Draft);
        next.restriction = Some(AssistantTurnRestriction::DiscussOnly);
    })?;
    assert_eq!(
        turn_defaults_at(remote, &fixture.record)?,
        TurnDefaults {
            purpose: Some(AssistantTurnPurpose::Draft),
            restriction: Some(AssistantTurnRestriction::DiscussOnly),
        }
    );

    let mut foreign = fixture.record.clone();
    foreign.instance.instance_id =
        AssistantInstanceId::parse("other").map_err(|_| "other instance")?;
    assert!(turn_defaults_at(remote, &foreign).is_err());
    let missing = remote.join("missing");
    assert!(turn_defaults_at(&missing, &fixture.record).is_err());
    assert!(!missing.exists());
    std::fs::write(fixture.path.join(FILE), b"{}")?;
    assert!(turn_defaults_at(remote, &fixture.record).is_err());
    Ok(())
}

#[test]
fn a_write_needs_its_lock_and_its_authority() -> TestResult {
    let fixture = fixture()?;
    let key = &fixture.record.instance;
    let writer = Writer::begin(&fixture.directory, key)?;
    assert!(matches!(
        Writer::begin(&fixture.directory, key),
        Err(HostError::Busy(_))
    ));
    let next = writer.read()?.commit(mark(1));
    assert!(writer.save(&next, || false).is_err());
    assert_eq!(writer.read()?.revision, 0);
    // The defaults themselves are never stored.
    assert!(writer.save(&Settings::default(), || true).is_err());
    writer.save(&next, || true)?;
    assert_eq!(writer.read()?.revision, 1);
    Ok(())
}

#[test]
fn only_the_latest_requests_are_remembered() -> TestResult {
    let fixture = fixture()?;
    for _ in 0..40 {
        fixture.store(|_| {})?;
    }
    let settings = current(&fixture.directory, &fixture.record)?;
    assert_eq!(settings.revision, 40);
    assert_eq!(settings.marks.len(), 32);
    assert!(settings.committed(mark(40).id).is_some());
    assert!(settings.committed(mark(8).id).is_none());
    Ok(())
}

#[test]
fn a_message_can_only_make_a_stored_restriction_stricter() {
    use AssistantTurnRestriction as R;
    let stored = |restriction| TurnDefaults {
        purpose: None,
        restriction,
    };
    assert_eq!(stored(None).restricted(None), None);
    assert_eq!(
        stored(None).restricted(Some(R::ReadOnly)),
        Some(R::ReadOnly)
    );
    assert_eq!(stored(Some(R::NoTools)).restricted(None), Some(R::NoTools));
    assert_eq!(
        stored(Some(R::NoTools)).restricted(Some(R::ReadOnly)),
        Some(R::NoTools)
    );
    assert_eq!(
        stored(Some(R::NoTools)).restricted(Some(R::DiscussOnly)),
        Some(R::DiscussOnly)
    );
}

#[test]
fn reflection_follows_the_assistant_and_never_falls_back_to_it() -> TestResult {
    let fixture = fixture()?;
    let home = tempfile::tempdir()?;
    let config = harw_config::discover_config(&[home.path().to_path_buf()])?;
    let route = |record: &PersonalUiaRecord| reflection_route(&config, &fixture.directory, record);
    // Without any model the same error as before.
    assert!(matches!(route(&fixture.record), Err(HostError::Revoked)));
    let mut record = fixture.record.clone();
    record.model_route = Some(PersonalUiaModelRoute {
        provider: harw_types::ProviderId::try_from_str("menu-provider")?,
        model: harw_types::ModelId::try_from_str("assistant")?,
    });
    assert!(route(&record)? == record.model_route.clone().ok_or("no route")?);
    fixture.store(|next| next.reflection = model("reflection"))?;
    // The chosen model is not in any approved menu.
    assert!(matches!(route(&record), Err(HostError::Revoked)));
    Ok(())
}
