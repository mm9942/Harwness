//! Effective capabilities and governed local work for a provisioned Personal UIA.

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use harw_extension_api::approval_mode::ApprovalMode;
use harw_operations::adapter::CommandAdapter;
use harw_runtime::{
    EntryKind, RuntimeAssembly, RuntimeSpec,
    uia_capabilities::{Capability, resolve_operator_command, tool_inventory},
};
use harw_session_host::{membership::VerifiedUserMembership, uia_catalog::PersonalUiaModelRoute};
use harw_tui::{
    FixedAgentUiRestrictions, TuiClientSources, TuiRunOptions, TuiSessionWiring,
    WorkDriverLaunchPhase,
};
use harw_types::{ContentDigest, DeviceId, IngressSurface, SessionId, WorkId};
use serde::{Deserialize, Serialize};

use crate::{
    chat::{ChatStartup, assemble_personal_uia_work},
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    runtime_entry::{local_principal, runtime_spec},
};

mod origin;
pub(crate) use origin::workspace_fingerprint;
pub(crate) mod activity;
#[cfg(test)]
pub(crate) mod goal_fixture;
mod routes;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    #[default]
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
    Work,
}

#[derive(Serialize)]
struct Projection<'a> {
    version: u8,
    instance: &'a harw_protocol::uia::AssistantInstanceKey,
    purpose: Purpose,
    surface: &'static str,
    configured_conversation: bool,
    definition: &'a harw_protocol::uia::DefinitionRef,
    config_revision: std::num::NonZeroU64,
    coordinator: &'a harw_types::NodeId,
    local_operator: routes::Operations,
    work_policy: Option<routes::WorkPolicy>,
    capabilities: Vec<Capability>,
    work_driver: bool,
    last_work: Option<origin::WorkOrigin>,
}

pub(crate) fn list(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    purpose: Purpose,
    allow_reviewed_stop: bool,
) -> Result<(), String> {
    if allow_reviewed_stop && (purpose != Purpose::Work || instance.is_none()) {
        return Err(
            "Für eine Stoppprüfung sind --purpose work und --instance erforderlich.".into(),
        );
    }
    let (home, target) = open_target(global, device, instance)?;
    let target = Arc::new(target);
    let mounted = if purpose == Purpose::Work {
        Some(assemble(
            global,
            &home,
            Arc::clone(&target),
            allow_reviewed_stop,
        )?)
    } else {
        None
    };
    let capabilities = mounted
        .as_ref()
        .map(inventory)
        .transpose()?
        .unwrap_or_default();
    let last_work = target
        .with_current_work_directory(origin::latest)
        .map_err(|error| error.to_string())?;
    let projection = Projection {
        version: 1,
        instance: &target.record().instance,
        purpose,
        surface: if mounted.is_some() {
            "local_approved_workspace"
        } else {
            "personal_conversation"
        },
        configured_conversation: target.record().is_active()
            && target.record().model_route.is_some(),
        definition: &target.record().definition,
        config_revision: target.record().config_revision,
        coordinator: &target.record().coordinator_node,
        local_operator: routes::inventory(&home, &target, mounted.is_some())
            .map_err(|error| error.to_string())?,
        work_policy: mounted
            .is_some()
            .then(|| routes::work_policy(&capabilities)),
        capabilities,
        work_driver: mounted
            .as_ref()
            .is_some_and(|mount| driver_endpoint(&mount.assembly, &home, &target).is_some()),
        last_work,
    };
    let mut text = vec![format!(
        "Personal UIA · {} · {:?}",
        projection.instance.instance_id.as_str(),
        purpose
    )];
    if projection.configured_conversation {
        text.push("Personal conversation has a configured model route.".into());
    }
    if let Some(work) = &projection.last_work {
        text.push(format!(
            "Last linked work session: {}",
            work.session.as_str()
        ));
    }
    text.extend(projection.local_operator.summary());
    for capability in &projection.capabilities {
        text.push(format!("{capability:?}"));
    }
    if projection.work_driver {
        text.push("WorkDriver can start an exact approved plan or goal in this workspace.".into());
    }
    let json = serde_json::to_value(&projection).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text.join("\n"), json)
}

pub(crate) fn work(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    allow_reviewed_stop: bool,
) -> Result<(), String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(
            "Personal UIA work requires an interactive terminal for exact approval decisions."
                .into(),
        );
    }
    let (home, target) = open_target(global, device, instance)?;
    let target = Arc::new(target);
    let mounted = assemble(global, &home, Arc::clone(&target), allow_reviewed_stop)?;
    let work = origin::WorkOrigin::new(
        target.record(),
        mounted.assembly.root_session_id().clone(),
        &home,
        mounted.assembly.sandbox().workspace().canonical_root(),
    )?;
    target
        .with_current_work_directory(|directory, record| origin::publish(directory, record, &work))
        .map_err(|error| error.to_string())?;

    let endpoint = driver_endpoint(&mounted.assembly, &home, &target);
    let workspace = mounted
        .assembly
        .sandbox()
        .workspace()
        .canonical_root()
        .to_path_buf();
    let spec = runtime_spec(
        EntryKind::Tui,
        &home,
        &workspace,
        local_principal(IngressSurface::Tui),
    );
    let activity_target = Arc::clone(&target);
    let activity_spec = spec.clone();
    let mut sources =
        TuiClientSources::default().with_work_driver_activity_filter(Arc::new(move |jobs, id| {
            let Some(endpoint) = endpoint else {
                return false;
            };
            let Some(route) =
                crate::chat_work_driver::personal_activity_route(jobs, &activity_spec.cwd, id)
            else {
                return false;
            };
            serde_json::from_slice::<DetachedOrigin>(&route).is_ok_and(|candidate| {
                candidate.endpoint == endpoint
                    && candidate.current_link(&activity_spec, &activity_target, id)
            })
        }));
    if let Some(endpoint) = endpoint {
        let launcher = crate::chat_work_driver::personal_launcher(
            &home,
            target.profile_name().to_owned(),
            mounted.assembly.sandbox().workspace().canonical_root(),
        );
        let detached_home = home.clone();
        let detached = DetachedOrigin {
            device: target.member().device.clone(),
            owner: owner_fingerprint(target.member())?,
            work,
            endpoint,
        };
        recover_catalog_work(&home, &mounted.assembly, target.clone(), &detached);
        sources = sources.with_work_driver(Arc::new(move |job, phase| {
            if !detached.work.require_workspace(&detached_home, &workspace)
                || !target
                    .record()
                    .model_route
                    .as_ref()
                    .is_some_and(|route| route_is_current(&spec, &target, route, detached.endpoint))
            {
                return Err("Personal UIA WorkDriver workspace or provider route changed.".into());
            }
            target
                .with_current_work_directory(|directory, record| {
                    origin::require_current(directory, record, &detached.work)?;
                    match phase {
                        WorkDriverLaunchPhase::Prepare => {
                            origin::link_job(directory, &detached.work, job)
                        }
                        WorkDriverLaunchPhase::Launch => {
                            origin::require_job(directory, &detached.work, job)
                        }
                    }
                })
                .map_err(|error| error.to_string())?;
            if phase == WorkDriverLaunchPhase::Prepare {
                crate::chat_work_driver::bind_personal_route(
                    &detached_home,
                    target.profile_name(),
                    job,
                    &detached,
                )?;
            }
            launcher(job, phase)
        }));
    }
    let title = format!(
        "Personal UIA work · {}",
        mounted.assembly.root_session_id().as_str()
    );
    harw_tui::run_tui_with_sources(
        mounted.assembly,
        TuiRunOptions {
            wiring: mounted.wiring,
            resume: None,
            verbose_tools: global.verbose,
            keybindings_path: None,
            fixed_agent: Some(FixedAgentUiRestrictions {
                hidden_commands: ["model", "uia-model", "permissions", "add-workdir"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                title,
                model_switch_allowlist: Some(Vec::new()),
            }),
        },
        sources,
    )
    .map_err(|error| error.to_string())
}

/// A coordinator work-session link recorded before WorkDriver publication.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DetachedOrigin {
    device: DeviceId,
    owner: ContentDigest,
    work: origin::WorkOrigin,
    endpoint: ContentDigest,
}

impl DetachedOrigin {
    /// The same filter protects the work session's job access and automatic
    /// recovery of a previously prepared launch.
    fn current_link(&self, spec: &RuntimeSpec, target: &Target, job: &WorkId) -> bool {
        self.work.require_workspace(&spec.home, &spec.cwd)
            && self.check(target, job).is_ok_and(|route| {
                target.record().profile_policy.is_none()
                    || route_is_current(spec, target, &route, self.endpoint)
            })
    }

    fn check(&self, target: &Target, job: &WorkId) -> Result<PersonalUiaModelRoute, String> {
        if self.device != target.member().device
            || self.owner != owner_fingerprint(target.member())?
        {
            return Err("WorkDriver personal approval belongs to another enrolled device.".into());
        }
        target
            .with_current_work_directory(|directory, record| {
                origin::require_current(directory, record, &self.work)?;
                origin::require_job(directory, &self.work, job)?;
                record
                    .model_route
                    .clone()
                    .ok_or(harw_session_host::HostError::Revoked)
            })
            .map_err(|error| error.to_string())
    }
}

fn owner_fingerprint(owner: &VerifiedUserMembership) -> Result<ContentDigest, String> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.work-owner/v1",
        &owner.user_id,
        &owner.tenant,
        &owner.device,
        &owner.node,
        owner.key_fingerprint,
        owner.issued_revision,
    ))
    .map_err(|error| error.to_string())?;
    Ok(ContentDigest::of(&bytes))
}

fn endpoint_fingerprint(
    config: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> Result<ContentDigest, String> {
    let provider = config
        .providers
        .get(route.provider.as_str())
        .filter(|provider| provider.enabled)
        .ok_or("WorkDriver personal provider is unavailable.")?;
    if !config
        .models
        .get(route.model.as_str())
        .is_some_and(|entry| {
            entry.provider == route.provider.as_str()
                && entry.id == route.model.as_str()
                && entry.capabilities.tool_calling != Some(false)
        })
    {
        return Err("WorkDriver personal model route is unavailable.".into());
    }
    if provider.api == harw_provider_http::CHATGPT_PLAN_API
        || (provider.api == "anthropic-messages" && provider.auth.is_none())
    {
        return Err(
            "WorkDriver personal provider lacks its exact request credential scope.".into(),
        );
    }
    let endpoint = harw_provider_http::ExactRequestAdmission::effective_endpoint(provider)
        .map_err(|_| "WorkDriver personal endpoint is unavailable.")?;
    // Bind routing configuration without resolving credential references.
    let headers: std::collections::BTreeMap<_, _> = provider.headers.iter().collect();
    let bytes = serde_json::to_vec(&(
        &provider.api,
        &endpoint,
        &provider.auth_header,
        provider
            .auth
            .as_ref()
            .map(harw_config::SecretRef::as_ref_string),
        provider
            .api_key
            .as_ref()
            .map(|key| ContentDigest::of(key.as_bytes())),
        headers,
        &provider.origin_allowlist,
        provider.gateway_identity_headers,
    ))
    .map_err(|_| "WorkDriver personal endpoint could not be bound.")?;
    Ok(ContentDigest::of(&bytes))
}

fn recover_catalog_work(
    home: &Path,
    assembly: &RuntimeAssembly,
    target: Arc<Target>,
    detached: &DetachedOrigin,
) {
    let endpoint = detached.endpoint;
    let home = home.to_path_buf();
    let workspace = assembly
        .sandbox()
        .workspace()
        .canonical_root()
        .to_path_buf();
    let profile = target.profile_name().to_owned();
    let spec = runtime_spec(
        EntryKind::Tui,
        &home,
        &workspace,
        local_principal(IngressSurface::Tui),
    );
    if let Err(error) = std::thread::Builder::new()
        .name("harw-personal-work-recovery".to_owned())
        .spawn(move || {
            let result = crate::chat_work_driver::recover_personal_ready(
                &home,
                &profile,
                &workspace,
                |id, bytes| {
                    serde_json::from_slice::<DetachedOrigin>(bytes).is_ok_and(|candidate| {
                        candidate.endpoint == endpoint && candidate.current_link(&spec, &target, id)
                    })
                },
            );
            if let Err(error) = result {
                tracing::warn!(%error, "could not recover exact personal WorkDriver launches");
            }
        })
    {
        tracing::warn!(%error, "could not start personal WorkDriver recovery");
    }
}

pub(crate) fn build_detached_provider(
    home: &Path,
    workspace: &Path,
    job: &WorkId,
    config: &harw_config::ResolvedConfig,
    bytes: &[u8],
) -> Result<Arc<dyn harw_core::ModelProvider>, String> {
    let binding: DetachedOrigin =
        serde_json::from_slice(bytes).map_err(|_| "Invalid WorkDriver personal origin.")?;
    if !binding.work.require_workspace(home, workspace) {
        return Err("WorkDriver personal origin belongs to another workspace.".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(
        home,
        &binding.device,
        Some(binding.work.instance_id()),
    ))?;
    let route = binding.check(&target, job)?;
    if approved_endpoint(home, &target, config, &route)? != binding.endpoint {
        return Err("WorkDriver personal endpoint changed after approval.".into());
    }
    let resolver =
        crate::secret_store::open_personal_uia_secret_resolver(home, config, &route.provider)?;
    let spec = runtime_spec(
        EntryKind::Tui,
        home,
        workspace,
        local_principal(IngressSurface::Tui),
    );
    let root = workspace.to_path_buf();
    let trusted_home = home.to_path_buf();
    let job = job.clone();
    let approved_route = route.clone();
    let admission = Arc::new(move || {
        binding.work.require_workspace(&trusted_home, &root)
            && binding.check(&target, &job).is_ok()
            && route_is_current(&spec, &target, &approved_route, binding.endpoint)
    });
    harw_runtime::model::build_personal_work_model(
        home,
        config,
        &route.provider,
        &route.model,
        resolver
            .as_ref()
            .map(|resolver| resolver as &dyn harw_runtime::SecretResolver),
        admission,
    )
    .map_err(|error| error.to_string())
}

/// Bind the effective workspace endpoint to the owner's gateway policy.
/// A trusted project may overlay the runtime configuration, but it cannot
/// select the followed role or add destinations to the approved set.
fn approved_endpoint(
    home: &Path,
    target: &Target,
    effective: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> Result<ContentDigest, String> {
    use crate::personal_uia_model::{authorizes_follow, followed_selection, profile_destination};

    let endpoint = endpoint_fingerprint(effective, route)?;
    let Some(policy) = &target.record().profile_policy else {
        return Ok(endpoint);
    };
    let unavailable = || "Personal UIA WorkDriver profile authorization changed.".to_owned();
    if harw_home::active_profile_name(home) != target.profile_name() {
        return Err(unavailable());
    }
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let gateway =
        harw_config::discover_config(&[home.to_path_buf(), profile]).map_err(|_| unavailable())?;
    let selected = followed_selection(&gateway, policy).map_err(|_| unavailable())?;
    let provider = route.provider.as_str();
    if &selected.route != route
        || policy.destinations.get(provider) != Some(&profile_destination(effective, provider)?)
        || crate::personal_uia_cycle::execution::destination(effective, route).ok()
            != Some(selected.destination)
    {
        return Err(unavailable());
    }

    // Model and workspace resolution run outside the policy locks. Recheck
    // both the job owner and the possibly different policy signer together.
    target
        .with_current_catalog(|_, record| {
            if record.model_route.as_ref() != Some(route)
                || harw_home::active_profile_name(home) != target.profile_name()
                || !authorizes_follow(target.remote_dir(), record)
            {
                return Err(harw_session_host::HostError::Revoked);
            }
            Ok(endpoint)
        })
        .map_err(|_| unavailable())
}

fn route_is_current(
    spec: &RuntimeSpec,
    target: &Target,
    route: &PersonalUiaModelRoute,
    expected: ContentDigest,
) -> bool {
    let loaded = if target.record().profile_policy.is_some() {
        harw_runtime::load_config_for_profile(spec, target.profile_name())
    } else {
        harw_runtime::load_config(spec)
    };
    loaded.is_ok_and(|(config, _)| {
        approved_endpoint(&spec.home, target, &config, route).is_ok_and(|actual| actual == expected)
    })
}

struct MountedWork {
    assembly: Arc<RuntimeAssembly>,
    wiring: TuiSessionWiring,
}

fn open_target(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
) -> Result<(PathBuf, Target), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device).map_err(|_| "Invalid enrolled device ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    Ok((home, target))
}

fn assemble(
    global: &GlobalArgs,
    home: &Path,
    target: Arc<Target>,
    allow_reviewed_stop: bool,
) -> Result<MountedWork, String> {
    target
        .record()
        .require_active()
        .map_err(|error| error.to_string())?;
    if global.agent.is_some()
        || global.model.is_some()
        || !global.add_dir.is_empty()
        || global.goal.is_some()
        || global
            .approval
            .is_some_and(|mode| mode != ApprovalMode::AlwaysAsk)
    {
        return Err("Personal UIA work uses its approved definition, model, workspace and exact approvals. Set goals in the work session.".into());
    }
    let record = target.record().clone();
    let route = record
        .model_route
        .clone()
        .ok_or("Approve a model route for this Personal UIA first.")?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let spec: RuntimeSpec = runtime_spec(
        EntryKind::Tui,
        home,
        &cwd,
        local_principal(IngressSurface::Tui),
    );
    let (reviewed, _) = harw_runtime::load_config(&spec).map_err(|error| error.to_string())?;
    let endpoint = approved_endpoint(home, &target, &reviewed, &route)?;
    let workspace = Arc::new(OnceLock::<(PathBuf, ContentDigest)>::new());
    let admission: harw_runtime::model::PersonalWorkAdmission = {
        let workspace = Arc::clone(&workspace);
        let target = Arc::clone(&target);
        let trusted_home = home.to_path_buf();
        let spec = spec.clone();
        let approved_route = route.clone();
        Arc::new(move || {
            crate::personal_uia_lifecycle::hosted_here(&trusted_home, target.record())
                && target
                    .with_current_catalog(|_, record| record.require_active())
                    .is_ok()
                && workspace.get().is_some_and(|(root, expected)| {
                    origin::workspace_fingerprint(&trusted_home, root)
                        .is_ok_and(|actual| actual == *expected)
                })
                && route_is_current(&spec, &target, &approved_route, endpoint)
        })
    };
    let planning = crate::prepare_planning_startup(&spec, global.mode.as_deref(), None)?;
    let startup = ChatStartup {
        mode: planning.mode,
        plan: planning.services.to_runtime(),
        goal_context: planning.goal_context,
        approval: Some(ApprovalMode::AlwaysAsk),
        model: None,
        agent: None,
    };
    let mut session = SessionId::new();
    if session == record.canonical_session {
        session = SessionId::new();
    }
    let driver = activity::control::bind(
        &session,
        home,
        Arc::clone(&target),
        Arc::clone(&admission),
        Arc::clone(&workspace),
        endpoint,
        allow_reviewed_stop,
    )?;
    let (assembly, wiring) = assemble_personal_uia_work(
        spec,
        startup,
        session,
        record.definition.clone(),
        route.clone(),
        admission,
        driver,
    )?;
    if !assembly.root_is_uia()
        || assembly.root_session_id() == &record.canonical_session
        || assembly.resolved_root_route(None, None)
            != (
                Some(route.provider.as_str().to_owned()),
                Some(route.model.as_str().to_owned()),
            )
    {
        return Err("The assembled UIA work root does not match the authorized selection.".into());
    }
    if approved_endpoint(home, &target, assembly.config(), &route)? != endpoint {
        return Err("Personal UIA model route changed during work assembly.".into());
    }
    let root = assembly
        .sandbox()
        .workspace()
        .canonical_root()
        .to_path_buf();
    let fingerprint = origin::workspace_fingerprint(home, &root)?;
    workspace
        .set((root, fingerprint))
        .map_err(|_| "Personal UIA work workspace already bound.")?;
    Ok(MountedWork { assembly, wiring })
}

fn driver_endpoint(
    assembly: &RuntimeAssembly,
    home: &Path,
    target: &Target,
) -> Option<ContentDigest> {
    let config = assembly.config();
    if !config.harness.tools.plan.enabled
        || !config.harness.tools.plan.persist
        || !assembly
            .sandbox()
            .permissions()
            .contains(harw_authority::Permission::ExecuteProcess)
    {
        return None;
    }
    let route = target.record().model_route.as_ref()?;
    approved_endpoint(home, target, config, route).ok()
}

fn inventory(mount: &MountedWork) -> Result<Vec<Capability>, String> {
    let assembly = &mount.assembly;
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let (turn_events, _) = tokio::sync::mpsc::unbounded_channel();
    let root = assembly
        .new_root_session(
            assembly.root_session_id().clone(),
            events,
            turn_events,
            None,
        )
        .map_err(|error| error.to_string())?;
    let mut capabilities = tool_inventory(&root.session).map_err(|error| error.to_string())?;
    capabilities.retain(|capability| match capability {
        Capability::Direct { tool } | Capability::Delegated { tool } => {
            let name = tool.canonical_name.as_str();
            (harw_runtime::model::personal_work_model_tool_allowed(name)
                && harw_runtime::model::personal_work_model_tool_allowed(tool.name.as_str()))
                || (tool.name.as_str() == name
                    && matches!(name, "work_driver.status" | "work_driver.stop")
                    && assembly.operations().find_by_name(name).is_some())
        }
        _ => true,
    });
    for adapter in assembly
        .operations()
        .iter()
        .flat_map(|op| CommandAdapter::from_operation(Arc::clone(op)))
    {
        let capability = resolve_operator_command(assembly.principal(), Some(&adapter));
        if matches!(&capability, Capability::OperatorOnly { command, .. }
            if !["model", "uia-model", "permissions", "add-workdir"].contains(&command.trim_start_matches('/')))
        {
            capabilities.push(capability);
        }
    }
    Ok(capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::{ModelId, ProviderId};

    #[test]
    fn restored_approval_cannot_cross_device_reenrollment() -> Result<(), Box<dyn std::error::Error>>
    {
        let owner = VerifiedUserMembership {
            user_id: "fixture-owner".into(),
            tenant: harw_types::TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("fixture-device")?,
            node: harw_types::NodeId::try_from_str("fixture-node")?,
            key_fingerprint: [1; 32],
            issued_revision: 1,
        };
        let original = owner_fingerprint(&owner)?;
        let reenrolled = VerifiedUserMembership {
            issued_revision: 2,
            ..owner.clone()
        };
        let replacement = VerifiedUserMembership {
            key_fingerprint: [2; 32],
            ..owner
        };
        assert_ne!(original, owner_fingerprint(&reenrolled)?);
        assert_ne!(original, owner_fingerprint(&replacement)?);
        Ok(())
    }

    #[test]
    fn detached_endpoint_binding_changes_with_destination_or_transport()
    -> Result<(), Box<dyn std::error::Error>> {
        let route = PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("fixture-provider")?,
            model: ModelId::try_from_str("fixture-model")?,
        };
        let mut config = harw_config::ResolvedConfig::default();
        config.providers.insert(
            "fixture-provider".to_owned(),
            serde_json::from_value(serde_json::json!({
                "name": "fixture-provider",
                "api": "openai-responses",
                "base_url": "https://first.example/v1",
            }))?,
        );
        config.models.insert(
            "fixture-model".to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": "fixture-model",
                "provider": "fixture-provider",
            }))?,
        );
        let original = endpoint_fingerprint(&config, &route)?;
        let provider = config
            .providers
            .get_mut("fixture-provider")
            .ok_or("provider fixture")?;
        provider.base_url = "https://second.example/v1".to_owned();
        assert_ne!(original, endpoint_fingerprint(&config, &route)?);
        let provider = config
            .providers
            .get_mut("fixture-provider")
            .ok_or("provider fixture")?;
        provider.base_url = "https://first.example/v1/".to_owned();
        assert_eq!(original, endpoint_fingerprint(&config, &route)?);
        let provider = config
            .providers
            .get_mut("fixture-provider")
            .ok_or("provider fixture")?;
        provider.api = "openai-chat".to_owned();
        assert_ne!(original, endpoint_fingerprint(&config, &route)?);
        Ok(())
    }
}
