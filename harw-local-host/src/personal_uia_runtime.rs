//! A private model runtime for one catalog-bound personal UIA.

use std::io;
use std::sync::Arc;

use harw_core::{ConversationHistory, StateStore, state_store::StateStoreResult};
use harw_extension_api::ExtFuture;
use harw_protocol::{items::TurnItem, uia::AssistantInstanceRef};
use harw_runtime::{
    EntryKind, ModelSource, PersonalUiaBinding, PersonalUiaComposer, RuntimeAssembly, RuntimeError,
    RuntimeResult, RuntimeSpec, RuntimeStores, SecretResolver,
};
use harw_session_host::uia_catalog::PersonalUiaRecord;
use harw_session_store::SessionStoreError;
use harw_types::SessionId;

/// Builds the private composer for the exact approved catalog binding.
///
/// The trusted coordinator supplies its live instance reference and owns the
/// resulting composer. The supplied profile and model source are local
/// operator configuration. The mount exposes no transcript port, and each
/// turn must still lease the host's ordered writer.
///
/// # Errors
/// Rejects a mismatched scope, coordinator, UIA definition or model route,
/// as well as a profile that cannot build the configured named UIA.
pub fn build_personal_uia_composer(
    instance: &AssistantInstanceRef,
    record: &PersonalUiaRecord,
    spec: RuntimeSpec,
    model: ModelSource,
    resolver: Option<Arc<dyn SecretResolver + Send + Sync>>,
) -> RuntimeResult<PersonalUiaComposer> {
    instance.validate().map_err(|_| invalid_binding())?;
    record
        .definition
        .validate()
        .map_err(|_| invalid_binding())?;
    if instance.key != record.instance
        || instance.coordinator.node != record.coordinator_node
        || instance.coordinator.key_fingerprint != record.coordinator_key
    {
        return Err(invalid_binding());
    }
    if !matches!(spec.entry, EntryKind::OneShot | EntryKind::Tui)
        || spec.active_agent.is_some()
        || spec.embedded.is_some()
        || spec.child_backend.is_some()
        || spec.model_override.is_some()
    {
        return Err(RuntimeError::Config {
            detail: "personal UIA needs its locally configured named root profile".to_owned(),
        });
    }
    let route = record.model_route.as_ref().ok_or_else(invalid_route)?;
    let binding = PersonalUiaBinding {
        instance: instance.clone(),
        canonical_session: record.canonical_session.clone(),
        definition: record.definition.clone(),
        config_revision: record.config_revision,
    };
    // Only an explicitly approved menu may set an effort on this isolated
    // root. It does not update the ordinary profile or any worker settings.
    let mut spec = spec;
    spec.reasoning_effort = record.device_effort();
    let builder = RuntimeAssembly::builder(spec)
        .personal_compose(binding.clone(), route.provider.clone(), route.model.clone())
        .model(model)
        .stores(RuntimeStores {
            state_store: Arc::new(LeasedTranscriptOnly),
            job_store: None,
            approval_store: None,
        });
    let builder = match resolver {
        Some(resolver) => builder.secret_resolver(resolver),
        None => builder,
    };
    builder.build()?.new_personal_composer(binding)
}

fn invalid_binding() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal UIA catalog binding does not match the mounted instance".to_owned(),
    }
}

fn invalid_route() -> RuntimeError {
    RuntimeError::Provider {
        detail: "personal UIA model route does not match its catalog approval".to_owned(),
    }
}

// Builder compatibility only. The personal turn uses the host's admitted
// store, which the composer receives from its per-turn writer lease.
struct LeasedTranscriptOnly;

impl StateStore for LeasedTranscriptOnly {
    fn save_turn<'a>(
        &'a self,
        _sid: &'a SessionId,
        _item: &'a TurnItem,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Err(lease_required()) })
    }

    fn load_history<'a>(
        &'a self,
        _sid: &'a SessionId,
    ) -> ExtFuture<'a, StateStoreResult<ConversationHistory>> {
        Box::pin(async { Err(lease_required()) })
    }

    fn save_history<'a>(
        &'a self,
        _sid: &'a SessionId,
        _history: &'a ConversationHistory,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async { Err(lease_required()) })
    }
}

fn lease_required() -> harw_core::state_store::StateStoreError {
    SessionStoreError::Io(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "personal UIA transcript requires an admitted writer",
    ))
    .into()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::NonZeroU64;

    use harw_core::{EchoModelProvider, PinnedModelProvider};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_types::{
        ContentDigest, IngressSurface, ModelId, NodeId, PermissionTier, Principal, PrincipalKind,
        ProviderId, TenantId,
    };

    use super::*;

    #[test]
    fn mounts_only_the_named_catalog_uia_and_approved_route()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let home = fixture.path().join("home");
        let workspace = fixture.path().join("workspace");
        fs::create_dir(&workspace)?;
        fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
        let profile = home.join("profiles/default");
        let agent = profile.join("agents/personal-fixture");
        fs::create_dir_all(&agent)?;
        fs::create_dir_all(profile.join("providers"))?;
        fs::create_dir_all(profile.join("models"))?;
        let definition_id = "harwness.agent.personal-fixture@1";
        fs::write(
            agent.join("definition.toml"),
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"{definition_id}\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"chat\"\n"
            ),
        )?;
        fs::write(
            profile.join("config.toml"),
            "default_provider = \"fixture-provider\"\ndefault_model = \"ordinary-model\"\n[memory]\nenabled = true\ncontext_ledger = true\n",
        )?;
        fs::write(
            profile.join("providers/fixture-provider.toml"),
            "name = \"fixture-provider\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:11434/v1\"\nauth_header = \"none\"\n",
        )?;
        fs::write(
            profile.join("models/fixture-model.toml"),
            "id = \"fixture-model\"\nprovider = \"fixture-provider\"\n",
        )?;
        fs::write(
            profile.join("models/ordinary-model.toml"),
            "id = \"ordinary-model\"\nprovider = \"fixture-provider\"\n",
        )?;
        let spec = RuntimeSpec {
            entry: EntryKind::OneShot,
            home: home.clone(),
            cwd: workspace.clone(),
            principal: Principal::trusted_ingress(
                PrincipalKind::Human,
                "fixture-coordinator",
                IngressSurface::Cli,
                PermissionTier::Owner,
            ),
            mode_override: None,
            active_agent: None,
            reasoning_effort: None,
            approval_override: None,
            model_override: None,
            embedded: None,
            child_backend: None,
        };
        let (_, definitions, _) = harw_runtime::load_config_with_agents(&spec)?;
        let digest = definitions
            .executable_agents
            .get(definition_id)
            .ok_or("missing fixture UIA definition")?
            .snapshot_id()
            .to_string()
            .parse::<ContentDigest>()?;
        let node = NodeId::try_from_str("fixture-node")?;
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::from_str("fixture-tenant"),
                    user_id: "fixture-user".to_owned(),
                },
                instance_id: AssistantInstanceId::parse("personal-fixture")?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let route = PersonalUiaModelRoute {
            provider: ProviderId::from("fixture-provider"),
            model: ModelId::from("fixture-model"),
        };
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: instance.key.clone(),
            coordinator_node: instance.coordinator.node.clone(),
            coordinator_key: instance.coordinator.key_fingerprint,
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: definition_id.to_owned(),
                revision: NonZeroU64::MIN,
                digest,
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(route.clone()),
        };
        let model_source = |route: &PersonalUiaModelRoute| {
            ModelSource::Override(Arc::new(PinnedModelProvider::new(
                Arc::new(EchoModelProvider::new("fixture reply")),
                Some(route.provider.clone()),
                Some(route.model.clone()),
            )))
        };

        let mut other = record.clone();
        other.instance.scope.user_id = "other-user".to_owned();
        assert!(matches!(
            build_personal_uia_composer(
                &instance,
                &other,
                spec.clone(),
                model_source(&route),
                None
            ),
            Err(RuntimeError::Trust { .. })
        ));
        let mut other = record.clone();
        other.model_route = None;
        assert!(matches!(
            build_personal_uia_composer(
                &instance,
                &other,
                spec.clone(),
                model_source(&route),
                None
            ),
            Err(RuntimeError::Provider { .. })
        ));
        let mut other = record.clone();
        let other_route = PersonalUiaModelRoute {
            provider: route.provider.clone(),
            model: ModelId::from("other-model"),
        };
        other.model_route = Some(other_route.clone());
        assert!(matches!(
            build_personal_uia_composer(
                &instance,
                &other,
                spec.clone(),
                model_source(&other_route),
                None
            ),
            Err(RuntimeError::Provider { .. })
        ));
        let mut other = record.clone();
        other.definition.digest = ContentDigest::of(b"other definition");
        assert!(matches!(
            build_personal_uia_composer(
                &instance,
                &other,
                spec.clone(),
                model_source(&route),
                None
            ),
            Err(RuntimeError::Trust { .. })
        ));
        let composer =
            build_personal_uia_composer(&instance, &record, spec, ModelSource::Configured, None)?;
        assert_eq!(
            composer.binding().canonical_session,
            record.canonical_session
        );
        assert!(composer.binding().instance == instance);
        assert!(composer.binding().definition == record.definition);
        assert_eq!(composer.binding().config_revision, record.config_revision);
        assert!(!workspace.join(".harw").exists());
        assert!(!home.join("context-ledger").exists());
        Ok(())
    }
}
