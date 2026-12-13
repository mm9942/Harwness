use std::{num::NonZeroU64, os::unix::fs::PermissionsExt as _};

use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
};
use harw_types::{NodeId, SessionId, TenantId};

use super::*;
type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture() -> Result<PersonalUiaRecord, Box<dyn std::error::Error>> {
    Ok(PersonalUiaRecord {
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("persona-issuer")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("persona-tenant")?,
                user_id: "u_10000000000000000000000000000000".to_owned(),
            },
            instance_id: AssistantInstanceId::parse("first")?,
        },
        coordinator_node: NodeId::try_from_str("persona-coordinator")?,
        coordinator_key: [2; 32],
        canonical_session: SessionId::try_from_str("persona-session")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".to_owned(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"compiled base"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    })
}

#[test]
fn revision_survives_reopen_and_rollback_appends_to_the_exact_instance() -> TestResult {
    let folder = tempfile::tempdir()?;
    folder
        .path()
        .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    let instance = open_private(folder.path())?;
    let record = fixture()?;
    let empty = current(&instance, &record)?;
    assert_eq!(empty.revision, 0);
    let mut second = record.clone();
    second.instance.instance_id = AssistantInstanceId::parse("second")?;
    let first = append(
        &instance,
        folder.path(),
        &record,
        &empty,
        PersonalPersonaOverrides::new(Some("New name".to_owned()), None, None)?,
        ContentDigest::of(b"first receipt"),
        None,
    )?;
    assert_eq!(first.revision, 1);
    assert_eq!(current(&instance, &second)?.revision, 0);
    let renamed_ir = PersonalUiaRecord {
        definition: DefinitionRef {
            digest: ContentDigest::of(b"different compiled base"),
            ..record.definition.clone()
        },
        ..record.clone()
    };
    assert_eq!(current(&instance, &renamed_ir)?.revision, 0);
    let known_path = folder.path();
    let reopened = open_private(known_path)?;
    assert_eq!(current(&reopened, &record)?.fields.name(), Some("New name"));
    assert!(matches!(
        append(
            &reopened,
            known_path,
            &record,
            &empty,
            PersonalPersonaOverrides::default(),
            ContentDigest::of(b"stale receipt"),
            None,
        ),
        Err(HostError::Busy(_))
    ));
    let base = fields_at(&reopened, &record, 0)?;
    let rolled_back = append(
        &reopened,
        known_path,
        &record,
        &first,
        base,
        ContentDigest::of(b"owner approved rollback"),
        Some(0),
    )?;
    assert_eq!(rolled_back.revision, 2);
    assert_eq!(rolled_back.fields.name(), None);
    assert_eq!(fields_at(&reopened, &record, 1)?.name(), Some("New name"));
    assert_eq!(record.config_revision, NonZeroU64::MIN);
    Ok(())
}
