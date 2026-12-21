use std::{
    fs,
    os::unix::fs::DirBuilderExt as _,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef, DefinitionRef,
};
use harw_types::{DeviceId, NodeId, SessionId, TenantId};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    directory: tempfile::TempDir,
    catalog: Arc<PersonalUiaCatalog>,
    definitions: Arc<ConfigAgents>,
    request: AssistantPersonaRevisionRequest,
    record: PersonalUiaRecord,
    viewer: VerifiedUserMembership,
}

fn empty_catalog(path: &Path) -> TestResult<Arc<PersonalUiaCatalog>> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(Arc::new(PersonalUiaCatalog::open(path)?))
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let agent = root.join("agents/persona-fixture");
        fs::create_dir_all(&agent)?;
        let id = "harwness.agent.persona-fixture@1";
        fs::write(
            agent.join("definition.toml"),
            format!(
                "schema = 'harwness.agent/v1'\nid = '{id}'\nversion = '1.0.0'\n\
                 role = 'user-interface'\nspecialization = 'chat'\nname = 'Compass'\n\
                 description = 'Private fixture description'\n",
            ),
        )?;
        let config = harw_config::discover_config(std::slice::from_ref(&root))?;
        let definitions = Arc::new(ConfigAgents::from_config(&config)?);
        let digest = definitions
            .executable_agents
            .get(id)
            .ok_or("missing fixture UIA")?
            .snapshot_id()
            .to_string()
            .parse::<ContentDigest>()?;
        let coordinator = CoordinatorRef {
            node: NodeId::try_from_str("fixture-node")?,
            key_fingerprint: [1; 32],
            epoch: NonZeroU64::MIN,
        };
        let viewer = VerifiedUserMembership {
            user_id: "fixture-user".to_owned(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("fixture-device")?,
            node: NodeId::try_from_str("fixture-viewer")?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        };
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: coordinator.node.clone(),
                    issuer_key_fingerprint: coordinator.key_fingerprint,
                    tenant: viewer.tenant.clone(),
                    user_id: viewer.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("persona-fixture")?,
            },
            coordinator_node: coordinator.node.clone(),
            coordinator_key: coordinator.key_fingerprint,
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: id.to_owned(),
                revision: NonZeroU64::MIN,
                digest,
            },
            config_revision: NonZeroU64::MIN,
            model_route: None,
            profile_policy: None,
        };
        let request = AssistantPersonaRevisionRequest {
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator,
            },
            config_revision: record.config_revision,
            definition: record.definition.clone(),
        };
        let catalog = empty_catalog(&root.join("catalog"))?;
        catalog.compare_and_set(None, &record)?;
        Ok(Self {
            directory,
            catalog,
            definitions,
            request,
            record,
            viewer,
        })
    }

    fn provider(&self, catalog: Arc<PersonalUiaCatalog>) -> CatalogPersonalUiaPresentation {
        CatalogPersonalUiaPresentation::new(
            catalog,
            Arc::clone(&self.definitions),
            Arc::new(|_, _| AssistantAvailability::Offline),
        )
    }
}

#[test]
fn revision_reads_one_snapshot_from_the_host_record_without_another_catalog_lookup() -> TestResult {
    let fixture = Fixture::new()?;
    // The host holds the real catalog row. Any call back into the ordinary
    // presentation lookup would miss, even for this valid selection.
    let empty = empty_catalog(&fixture.directory.path().canonicalize()?.join("empty"))?;
    let count = Arc::new(AtomicU64::new(0));
    let calls = Arc::clone(&count);
    let provider = fixture
        .provider(empty)
        .with_owner_persona(move |instance, record| {
            assert!(instance.key == record.instance);
            let revision = calls.fetch_add(1, Ordering::SeqCst);
            let name = (revision == 1).then(|| "North".to_owned());
            Ok((name, revision))
        });
    assert!(provider.persona_revision_available());
    for (revision, name) in [(0, "Compass"), (1, "North"), (2, "Compass")] {
        let reply = fixture
            .catalog
            .with_exact_records(&[&fixture.record], || {
                provider.read_persona_revision(&fixture.request, &fixture.record, &fixture.viewer)
            })?
            .ok_or("missing persona revision")?;
        assert!(reply.validate_for(&fixture.request).is_ok());
        assert_eq!(reply.persona_revision, revision);
        assert!(reply.display_name == name);
        assert_eq!(count.load(Ordering::SeqCst), revision + 1);
    }
    Ok(())
}

#[test]
fn name_only_presentation_cannot_supply_a_revision_or_add_discovery_rights() -> TestResult {
    let fixture = Fixture::new()?;
    let provider = fixture.provider(Arc::clone(&fixture.catalog));
    assert!(!provider.persona_revision_available());
    let provider = provider.with_owner_display_name(|_, _| Ok(Some("North".to_owned())));
    assert!(!provider.persona_revision_available());
    assert!(
        provider
            .read_persona_revision(&fixture.request, &fixture.record, &fixture.viewer)?
            .is_none()
    );
    let check = |provider: &CatalogPersonalUiaPresentation| -> TestResult {
        let entry = provider
            .read_presentation(&fixture.request.instance, &fixture.viewer, true)?
            .ok_or("missing ordinary presentation")?;
        assert!(entry.display_name == "North");
        assert!(entry.description.is_none() && entry.avatar.is_none());
        assert!(entry.capabilities == [AssistantCapability::Discover]);
        Ok(())
    };
    check(&provider)?;
    let provider = provider.with_owner_persona(|_, _| Ok((Some("North".to_owned()), 3)));
    assert!(provider.persona_revision_available());
    check(&provider)?;
    let provider = provider.with_owner_display_name(|_, _| Ok(None));
    assert!(!provider.persona_revision_available());
    Ok(())
}

#[test]
fn mismatched_viewer_record_or_installed_definition_never_reads_owner_persona() -> TestResult {
    let fixture = Fixture::new()?;
    let provider = fixture
        .provider(Arc::clone(&fixture.catalog))
        .with_owner_persona(|_, _| Err(HostError::Revoked));
    let denied = |request: &AssistantPersonaRevisionRequest,
                  record: &PersonalUiaRecord,
                  viewer: &VerifiedUserMembership|
     -> TestResult {
        assert!(
            provider
                .read_persona_revision(request, record, viewer)?
                .is_none()
        );
        Ok(())
    };
    let request = &fixture.request;
    let record = &fixture.record;
    let viewer = &fixture.viewer;
    let mut other = viewer.clone();
    other.user_id = "another-user".to_owned();
    denied(request, record, &other)?;
    let mut other = viewer.clone();
    other.tenant = TenantId::try_from_str("another-tenant")?;
    denied(request, record, &other)?;
    let mut sibling = request.clone();
    sibling.instance.key.instance_id = AssistantInstanceId::parse("sibling")?;
    denied(&sibling, record, viewer)?;
    let mut moved = request.clone();
    moved.instance.coordinator.key_fingerprint = [3; 32];
    denied(&moved, record, viewer)?;
    let mut wrong_node = request.clone();
    wrong_node.instance.coordinator.node = NodeId::try_from_str("other-coordinator")?;
    denied(&wrong_node, record, viewer)?;
    let mut stale = request.clone();
    stale.config_revision = NonZeroU64::new(2).ok_or("fixture revision")?;
    denied(&stale, record, viewer)?;
    let mut changed = request.clone();
    changed.definition.digest = ContentDigest::of(b"another definition");
    denied(&changed, record, viewer)?;
    let mut mismatched = record.clone();
    mismatched.definition = changed.definition.clone();
    denied(&changed, &mismatched, viewer)?;
    Ok(())
}

#[test]
fn invalid_persona_name_or_read_error_never_falls_back_to_installed_name() -> TestResult {
    let fixture = Fixture::new()?;
    let provider = fixture
        .provider(Arc::clone(&fixture.catalog))
        .with_owner_persona(|_, _| Ok((Some("unsafe\nname".to_owned()), 3)));
    let request = &fixture.request;
    assert!(
        provider
            .read_persona_revision(request, &fixture.record, &fixture.viewer)?
            .is_none()
    );
    assert!(
        provider
            .read_presentation(&request.instance, &fixture.viewer, false)?
            .is_none()
    );
    let provider = provider.with_owner_persona(|_, _| Err(HostError::Revoked));
    assert!(matches!(
        provider.read_persona_revision(request, &fixture.record, &fixture.viewer),
        Err(HostError::Revoked)
    ));
    Ok(())
}
