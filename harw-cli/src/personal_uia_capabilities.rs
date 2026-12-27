//! Effective capabilities and governed local work for a provisioned Personal UIA.

use std::{
    collections::BTreeMap,
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use harw_extension_api::approval_mode::ApprovalMode;
use harw_operations::adapter::CommandAdapter;
use harw_protocol::uia::{
    AssistantContributionKind, AssistantInstanceId, AssistantRequestMode, AssistantToolParity,
    is_safe_display_name,
};
use harw_registry_defaults::ConfigAgents;
use harw_runtime::{
    EntryKind, RuntimeAssembly, RuntimeSpec,
    uia_capabilities::{
        Capability, UnavailableReason, compare_with_baseline, missing_reason, personal_tool,
        resolve_operator_command, tool_inventory,
    },
};
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{
        PersonalUiaModelRoute, PersonalUiaProfilePolicy, PersonalUiaRecord, PolicyScope,
    },
};
use harw_tools::ToolSpec;
use harw_tui::{
    FixedAgentUiRestrictions, TuiClientSources, TuiRunOptions, TuiSessionWiring,
    WorkDriverLaunchPhase,
};
use harw_types::{ContentDigest, DeviceId, IngressSurface, NodeId, SessionId, WorkId};
use serde::{Deserialize, Serialize};

use crate::{
    chat::{ChatStartup, assemble_personal_uia_work},
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_memory::installed_persona_base,
    personal_uia_policy,
    personal_uia_team::requests::{Asker, Offer, purpose_name},
    runtime_entry::{local_principal, runtime_spec},
};

mod origin;
pub(crate) use origin::workspace_fingerprint;
pub(crate) mod activity;
#[cfg(test)]
pub(crate) mod goal_fixture;
mod routes;
pub(crate) use remote::install;

/// Characters of the UIA name kept in the work window title.
const MAX_TITLE_NAME_CHARS: usize = 40;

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
    /// Coverage of the interactive CLI's built-in tools, as information only.
    parity: AssistantToolParity,
    work_driver: bool,
    last_work: Option<origin::WorkOrigin>,
    /// Assistants that this one can ask by itself at the moment.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    assistant_requests: Vec<AssistantRequests>,
}

#[derive(Serialize)]
struct AssistantRequests {
    target: AssistantInstanceId,
    purpose: AssistantContributionKind,
    mode: AssistantRequestMode,
    /// The owner accepts or declines each request first.
    ask_first: bool,
    remaining: u32,
    /// None means until the permission is withdrawn.
    expires_at: Option<jiff::Timestamp>,
}

impl From<Offer> for AssistantRequests {
    fn from(offer: Offer) -> Self {
        Self {
            target: offer.target,
            purpose: offer.purpose,
            mode: offer.mode,
            ask_first: offer.ask_first,
            remaining: offer.remaining,
            expires_at: offer.expires_at,
        }
    }
}

impl AssistantRequests {
    fn summary(&self) -> String {
        let end = match self.expires_at {
            Some(end) => format!("until {end}"),
            None => "until it is withdrawn".to_owned(),
        };
        format!(
            "May {} assistant {} for {}: {} left, {end}.",
            if self.ask_first {
                "propose to the owner to ask"
            } else {
                "ask"
            },
            self.target.as_str(),
            purpose_name(self.purpose),
            self.remaining
        )
    }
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
    // The same rule as in a turn of the conversation. An unreadable state
    // offers nothing.
    let conversation = target.record().is_active() && target.record().model_route.is_some();
    let offers = if mounted.is_none() && conversation {
        Asker::local(&target).map_or_else(Vec::new, |asker| asker.offers())
    } else {
        Vec::new()
    };
    let node = &target.record().coordinator_node;
    let (capabilities, parity) = match &mounted {
        Some(mount) => {
            let (mut capabilities, missing) = inventory(mount)?;
            let parity = compare_with_baseline(&mut capabilities, missing, Some(node));
            (capabilities, parity)
        }
        None => {
            let offered = if conversation {
                crate::personal_uia_chat_tools::offered_locally(&target)
            } else {
                Vec::new()
            };
            let missing = conversation_reason(target.record().model_route.as_ref());
            offered_inventory(missing, node, &offered)
        }
    };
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
        configured_conversation: conversation,
        definition: &target.record().definition,
        config_revision: target.record().config_revision,
        coordinator: &target.record().coordinator_node,
        local_operator: routes::inventory(&home, &target, mounted.is_some())
            .map_err(|error| error.to_string())?,
        work_policy: mounted
            .is_some()
            .then(|| routes::work_policy(&capabilities)),
        capabilities,
        parity,
        work_driver: mounted
            .as_ref()
            .is_some_and(|mount| driver_endpoint(&mount.assembly, &home, &target).is_some()),
        last_work,
        assistant_requests: offers.into_iter().map(AssistantRequests::from).collect(),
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
    text.extend(
        projection
            .assistant_requests
            .iter()
            .map(AssistantRequests::summary),
    );
    text.extend(projection.local_operator.summary());
    for capability in &projection.capabilities {
        if !matches!(capability, Capability::Unavailable { .. }) {
            text.push(format!("{capability:?}"));
        }
    }
    text.push(format!(
        "{} of {} built-in CLI tools are available here.",
        projection.parity.available, projection.parity.baseline
    ));
    text.extend(missing_summary(&projection.capabilities));
    if projection.work_driver {
        text.push("WorkDriver can start an exact approved plan or goal in this workspace.".into());
    }
    let json = serde_json::to_value(&projection).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text.join("\n"), json)
}

/// Why a built-in tool is missing from the personal conversation. The tools
/// that a turn would get now are listed beside it.
fn conversation_reason(route: Option<&PersonalUiaModelRoute>) -> UnavailableReason {
    match route {
        Some(_) => UnavailableReason::TurnDoesNotAllowTools,
        None => UnavailableReason::NotConfigured,
    }
}

/// The offered tools, and the whole baseline with one reason, because none of
/// its tools is mounted here.
fn offered_inventory(
    reason: UnavailableReason,
    node: &NodeId,
    offered: &[ToolSpec],
) -> (Vec<Capability>, AssistantToolParity) {
    let mut capabilities = offered.iter().filter_map(personal_tool).collect();
    let parity = compare_with_baseline(&mut capabilities, reason, Some(node));
    (capabilities, parity)
}

/// One line per reason with the names of all tools it concerns.
fn missing_summary(capabilities: &[Capability]) -> Vec<String> {
    let mut reasons = BTreeMap::<&str, Vec<&str>>::new();
    for capability in capabilities {
        if let Capability::Unavailable {
            tool: Some(tool),
            reason,
            ..
        } = capability
        {
            reasons
                .entry(reason_text(*reason))
                .or_default()
                .push(tool.as_str());
        }
    }
    reasons
        .into_iter()
        .map(|(reason, tools)| format!("Not available, {reason}: {}", tools.join(", ")))
        .collect()
}

fn reason_text(reason: UnavailableReason) -> &'static str {
    match reason {
        UnavailableReason::WorkSessionUnavailable => "no work session is open",
        UnavailableReason::ExecutionScopeUnavailable => "the session has no execution scope",
        UnavailableReason::TurnDoesNotAllowTools => "not offered in this conversation",
        UnavailableReason::ToolNotAdmitted => "not admitted in this work session",
        UnavailableReason::OperatorCommandNotAdmitted => "the command is not admitted",
        UnavailableReason::NodeUnreachable => "the node is not reachable",
        UnavailableReason::FeatureNotOffered => "the node does not offer the feature",
        UnavailableReason::NotConfigured => "no model route is approved",
        UnavailableReason::NotGranted => "the right is not granted",
    }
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
    let name = approved_name(&home, &target);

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
            if endpoint.is_none() {
                return false;
            }
            let Some(route) =
                crate::chat_work_driver::personal_activity_route(jobs, &activity_spec.cwd, id)
            else {
                return false;
            };
            // Older work keeps its own endpoint after a model change.
            serde_json::from_slice::<DetachedOrigin>(&route)
                .is_ok_and(|candidate| candidate.current_link(&activity_spec, &activity_target, id))
        }));
    // Requests for device access, when this machine hosts the gateway.
    if let Some(access) = crate::chat::access_source::for_profile(&home, target.profile_name()) {
        sources = sources.with_access_requests(access);
    }
    if let Some(endpoint) = endpoint {
        let launcher = crate::chat::capped_launcher(
            &home,
            crate::chat_work_driver::personal_launcher(
                &home,
                target.profile_name().to_owned(),
                mounted.assembly.sandbox().workspace().canonical_root(),
            ),
        );
        let detached_home = home.clone();
        let detached = DetachedOrigin {
            device: target.member().device.clone(),
            owner: owner_fingerprint(target.member())?,
            work,
            endpoint,
        };
        recover_catalog_work(&home, &mounted.assembly, target.clone());
        sources = sources.with_work_driver(Arc::new(move |job, phase| {
            // A further job needs the selected route, a bound one only its own.
            let route_stands = || match phase {
                WorkDriverLaunchPhase::Prepare => {
                    target.record().model_route.as_ref().is_some_and(|route| {
                        route_is_current(&spec, &target, route, detached.endpoint)
                    })
                }
                WorkDriverLaunchPhase::Launch => {
                    kept_route_current(&spec, &target, &detached.work, detached.endpoint)
                }
            };
            if !detached.work.require_workspace(&detached_home, &workspace) || !route_stands() {
                return Err("Personal UIA WorkDriver workspace or provider route changed.".into());
            }
            record_launch(&target, &workspace, &detached.work, job, phase)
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
    let title = work_title(name.as_deref(), mounted.assembly.root_session_id().as_str());
    harw_tui::run_tui_with_sources(
        mounted.assembly,
        TuiRunOptions {
            wiring: mounted.wiring,
            resume: None,
            verbose_tools: global.verbose,
            keybindings_path: None,
            fixed_agent: Some(FixedAgentUiRestrictions {
                // This interface already belongs to one UIA and mounts no
                // connector for a second Assistant pane.
                hidden_commands: [
                    "model",
                    "uia-model",
                    "permissions",
                    "add-workdir",
                    "assistant",
                ]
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

/// Bind or recheck one job of this exact work session. Binding a further job
/// is new work and needs the exact record of the session. A job bound before a
/// pause or a model change may still start.
fn record_launch(
    target: &Target,
    workspace: &Path,
    work: &origin::WorkOrigin,
    job: &WorkId,
    phase: WorkDriverLaunchPhase,
) -> Result<(), HostError> {
    match phase {
        WorkDriverLaunchPhase::Prepare => {
            target.with_current_work_directory(|directory, record| {
                origin::require_exact(directory, record, work)?;
                target.require_new_work()?;
                let project = personal_uia_policy::project_id(&workspace.canonicalize()?);
                personal_uia_policy::require_work(
                    target,
                    PolicyScope {
                        project: Some(&project),
                        session: Some(&work.session),
                    },
                )?;
                origin::link_job(directory, work, job)
            })
        }
        WorkDriverLaunchPhase::Launch => {
            target.with_continued_work_directory(|directory, record| {
                origin::require_current(directory, record, work)?;
                origin::require_job(directory, work, job)
            })
        }
    }
}

/// The launch check of a freshly published work session, without a terminal.
#[cfg(test)]
pub(crate) fn launch_fixture(
    home: &Path,
    workspace: &Path,
    target: &Target,
) -> Result<
    impl Fn(&WorkId, WorkDriverLaunchPhase) -> Result<(), HostError>,
    Box<dyn std::error::Error>,
> {
    let work = origin::WorkOrigin::new(target.record(), SessionId::new(), home, workspace)?;
    target.with_current_work_directory(|directory, record| {
        origin::publish(directory, record, &work)
    })?;
    let workspace = workspace.to_owned();
    Ok(move |job: &WorkId, phase: WorkDriverLaunchPhase| {
        record_launch(target, &workspace, &work, job, phase)
    })
}

/// The owner's confirmed Persona name, else the installed definition's name.
/// An unreadable Persona yields no name, never a possibly replaced one.
fn approved_name(home: &Path, target: &Target) -> Option<String> {
    target
        .with_current_work_directory(|directory, record| {
            let (_, config) = installed_persona_base(home, target, record)?;
            let persona = crate::personal_uia_persona::current(directory, record)?;
            if let Some(name) = persona.fields.name() {
                return Ok(Some(name.to_owned()));
            }
            let installed = ConfigAgents::from_config(&config).map_err(|_| HostError::NotFound)?;
            Ok(installed
                .agent_irs
                .get(&record.definition.id)
                .and_then(|definition| definition.name.clone()))
        })
        .ok()
        .flatten()
}

/// Names which are unsafe as single-line terminal text are left out entirely.
fn work_title(name: Option<&str>, session: &str) -> String {
    let neutral = format!("Personal UIA work · {session}");
    let Some(name) = name.filter(|name| is_safe_display_name(name)) else {
        return neutral;
    };
    let mut chars = name.chars();
    let mut shown: String = chars.by_ref().take(MAX_TITLE_NAME_CHARS).collect();
    if chars.next().is_some() {
        shown.truncate(shown.trim_end().len());
        shown.push('…');
    }
    format!("{shown} · {neutral}")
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
            && self.check(target, job).is_ok()
            && kept_route_current(spec, target, &self.work, self.endpoint)
    }

    /// Whether this admitted job may go on for its device. A message needs the
    /// standing grant of that device. Work of the local terminal needs none,
    /// but it does not outlive a configuration together with a withdrawn one.
    fn check(&self, target: &Target, job: &WorkId) -> Result<(), String> {
        if self.device != target.member().device
            || self.owner != owner_fingerprint(target.member())?
        {
            return Err("WorkDriver personal approval belongs to another enrolled device.".into());
        }
        target
            .with_continued_work_directory(|directory, record| {
                origin::require_current(directory, record, &self.work)?;
                origin::require_job(directory, &self.work, job)?;
                if self.work.granted() {
                    target.current_send_grant().map(drop)
                } else if self.work.exact_record(record) {
                    Ok(())
                } else {
                    target.require_no_withdrawn_grant()
                }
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
    let target = harw_config::ModelRef::new(route.provider.as_str(), route.model.as_str());
    if !config
        .find_model(&target)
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

fn recover_catalog_work(home: &Path, assembly: &RuntimeAssembly, target: Arc<Target>) {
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
                    serde_json::from_slice::<DetachedOrigin>(bytes)
                        .is_ok_and(|candidate| candidate.current_link(&spec, &target, id))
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
    binding.check(&target, job)?;
    // Always the route of the work itself, never the one selected now.
    let route = binding.work.route().clone();
    if kept_endpoint(home, &target, target.record(), config, &route)? != binding.endpoint {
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
    let admission = Arc::new(move || {
        binding.work.require_workspace(&trusted_home, &root)
            && binding.check(&target, &job).is_ok()
            && kept_route_current(&spec, &target, &binding.work, binding.endpoint)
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

/// The owner's configuration without any project, while the profile of the
/// target is still the active one.
fn gateway_config(home: &Path, target: &Target) -> Option<harw_config::ResolvedConfig> {
    if harw_home::active_profile_name(home) != target.profile_name() {
        return None;
    }
    let profile = harw_home::profile_dir(home, target.profile_name()).ok()?;
    harw_config::discover_config(&[home.to_path_buf(), profile]).ok()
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
    let gateway = gateway_config(home, target).ok_or_else(unavailable)?;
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

/// Whether the owner's policy still permits exactly this route. The current
/// selection does not matter, only the menu and the confirmed destination.
fn policy_keeps(
    policy: &PersonalUiaProfilePolicy,
    gateway: &harw_config::ResolvedConfig,
    effective: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> bool {
    use crate::{
        personal_uia_cycle::execution::destination,
        personal_uia_model::{approved_choice, profile_destination},
    };

    let provider = route.provider.as_str();
    let Some(confirmed) = policy.destinations.get(provider) else {
        return false;
    };
    let stands = |config: &harw_config::ResolvedConfig| {
        profile_destination(config, provider).is_ok_and(|actual| actual == *confirmed)
    };
    stands(gateway)
        && stands(effective)
        && destination(gateway, route).is_ok_and(|approved| {
            destination(effective, route).is_ok_and(|actual| actual == approved)
        })
        && (policy.device_choices.is_none() || approved_choice(gateway, policy, route).is_ok())
}

/// The endpoint of already admitted work under the live `record`. In contrast
/// to [`approved_endpoint`] its route need not be the selected one.
fn kept_endpoint(
    home: &Path,
    target: &Target,
    record: &PersonalUiaRecord,
    effective: &harw_config::ResolvedConfig,
    route: &PersonalUiaModelRoute,
) -> Result<ContentDigest, String> {
    use crate::personal_uia_model::authorizes_follow;

    let endpoint = endpoint_fingerprint(effective, route)?;
    let Some(policy) = &record.profile_policy else {
        return Ok(endpoint);
    };
    let unavailable = || "Personal UIA WorkDriver profile authorization changed.".to_owned();
    let gateway = gateway_config(home, target).ok_or_else(unavailable)?;
    if !policy_keeps(policy, &gateway, effective, route) {
        return Err(unavailable());
    }

    // The same recheck as for new work, but only the selection may differ.
    target
        .with_continued_catalog(|_, current| {
            if !current.same_route_authority(record)
                || harw_home::active_profile_name(home) != target.profile_name()
                || !authorizes_follow(target.remote_dir(), current)
            {
                return Err(HostError::Revoked);
            }
            Ok(endpoint)
        })
        .map_err(|_| unavailable())
}

/// Whether admitted work may still use its own route at the bound endpoint.
/// The policy comes from the live record, because the target can be older. This
/// loads configuration and takes target locks itself.
fn kept_route_current(
    spec: &RuntimeSpec,
    target: &Target,
    work: &origin::WorkOrigin,
    expected: ContentDigest,
) -> bool {
    let Ok(record) = target.with_continued_catalog(|_, record| Ok(record.clone())) else {
        return false;
    };
    let loaded = if record.profile_policy.is_some() {
        harw_runtime::load_config_for_profile(spec, target.profile_name())
    } else {
        harw_runtime::load_config(spec)
    };
    loaded.is_ok_and(|(config, _)| {
        kept_endpoint(&spec.home, target, &record, &config, work.route())
            .is_ok_and(|actual| actual == expected)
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
    crate::runtime_entry::refuse_isolated(home, &cwd, "Persönliche Assistenten-Arbeit")?;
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
        deferred_planning: planning.deferred,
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

/// What this work session can use, and why any other tool is missing.
fn inventory(mount: &MountedWork) -> Result<(Vec<Capability>, UnavailableReason), String> {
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
    Ok((capabilities, missing_reason(Some(&root.session))))
}

/// The remote view of the same comparison. This server opens no work session,
/// so it names the missing built-in tools and why. Only the tools that a turn of
/// the conversation would get now are ever reported as usable.
mod remote {
    use std::{
        collections::HashMap, fs::File, num::NonZeroU64, path::Path, sync::Arc, time::Instant,
    };

    use harw_protocol::{
        PortError,
        uia::{
            ASSISTANT_CAPABILITIES_PAGE, ASSISTANT_REVIEW_SECS,
            AssistantCapabilitiesAction as Action, AssistantCapabilitiesReply as Reply,
            AssistantCapabilitiesRequest as Request, AssistantCapabilitiesResult as Outcome,
            AssistantCapabilitySurface as Surface, AssistantInstanceRef, AssistantToolParity,
            AssistantToolRow,
        },
    };
    use harw_runtime::uia_capabilities::{UnavailableReason, wire_rows};
    use harw_session_host::{
        AssistantAdmission, AssistantCapabilitiesProvider, AssistantNotebookWitness, HostError,
        SessionHost, uia_catalog::PersonalUiaRecord,
    };
    use harw_tools::ToolSpec;
    use harw_types::{ContentDigest, NodeId};
    use jiff::{SignedDuration, Timestamp};

    use super::{conversation_reason, offered_inventory};
    use crate::personal_uia_workbench::setup::{Source, identity};

    /// Install the read-only tool inventory for the mounted instances.
    pub(crate) fn install(
        host: &SessionHost,
        home: &Path,
        remote: &Path,
        pinned: &File,
        profile: &str,
        instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
    ) -> Result<(), HostError> {
        let identity = identity(pinned)?;
        let mut sources = HashMap::new();
        for (instance, directory) in instances {
            let source = Source {
                home: home.to_owned(),
                remote: remote.to_owned(),
                profile: profile.to_owned(),
                identity,
                instance: instance.clone(),
                directory,
            };
            if sources.insert(instance, source).is_some() {
                return Err(HostError::Revoked);
            }
        }
        host.install_persistent_uia_capabilities(Arc::new(Fleet(sources)))
    }

    type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

    struct Fleet(HashMap<AssistantInstanceRef, Source>);

    impl AssistantCapabilitiesProvider for Fleet {
        fn execute(
            &self,
            admission: &AssistantAdmission,
            record: &PersonalUiaRecord,
            request: &Request,
            attached: &dyn Fn() -> bool,
        ) -> Result<Projection, HostError> {
            let source = self
                .0
                .get(admission.instance())
                .ok_or(HostError::NotFound)?;
            let visit = Visit {
                source,
                record,
                admission,
                revision: admission.grant_revision(),
                expires_at: admission.expires_at(),
            };
            visit.execute(request, attached)
        }
    }

    struct Visit<'a> {
        source: &'a Source,
        record: &'a PersonalUiaRecord,
        admission: &'a AssistantAdmission,
        revision: NonZeroU64,
        expires_at: Timestamp,
    }

    impl Visit<'_> {
        /// The tools that a turn of the conversation would get now.
        fn offered(&self) -> Vec<ToolSpec> {
            if self.record.model_route.is_none() {
                return Vec::new();
            }
            crate::personal_uia_chat_tools::offered(&self.source.home, self.admission, self.record)
        }

        fn current(&self) -> Result<(), HostError> {
            let source = self.source;
            let instance = &source.instance;
            if !self.record.is_active()
                || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
                || self.record.instance != instance.key
                || self.record.coordinator_node != instance.coordinator.node
                || self.record.coordinator_key != instance.coordinator.key_fingerprint
                || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
                || Timestamp::now() >= self.expires_at
            {
                return Err(HostError::Revoked);
            }
            source.current()
        }

        fn execute(
            &self,
            request: &Request,
            attached: &dyn Fn() -> bool,
        ) -> Result<Projection, HostError> {
            request.validate().map_err(|_| HostError::Revoked)?;
            if !attached()
                || request.instance != self.source.instance
                || request.grant_revision != self.revision
                || request.definition != self.record.definition
                || request.config_revision != self.record.config_revision
            {
                return Err(HostError::Revoked);
            }
            self.current()?;
            let started = Instant::now();
            let now = Timestamp::now();
            let until = now
                .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
                .map_err(|_| HostError::Revoked)?
                .min(self.expires_at);
            let Action::Inspect { surface, .. } = &request.action;
            let (reason, offered) = match surface {
                Surface::Conversation => (
                    conversation_reason(self.record.model_route.as_ref()),
                    self.offered(),
                ),
                Surface::Work => (UnavailableReason::WorkSessionUnavailable, Vec::new()),
            };
            let (rows, parity) = missing_tools(reason, &self.record.coordinator_node, &offered);
            let reply = Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: self.revision,
                checked_at: now,
                expires_at: until,
                result: page(&request.action, rows, parity)?,
            };
            reply
                .validate_for(request)
                .map_err(|_| HostError::Revoked)?;
            let witness = Witness {
                source: self.source.clone(),
                record: self.record.clone(),
                started,
                checked: now,
                until,
            };
            if !attached() || self.current().is_err() || !fresh(started, now, until) {
                return Err(HostError::Revoked);
            }
            Ok((reply, Box::new(witness)))
        }
    }

    /// The inventory of the local command in its form for the wire.
    fn missing_tools(
        reason: UnavailableReason,
        node: &NodeId,
        offered: &[ToolSpec],
    ) -> (Vec<AssistantToolRow>, AssistantToolParity) {
        let (capabilities, parity) = offered_inventory(reason, node, offered);
        (wire_rows(&capabilities), parity)
    }

    /// One page of exactly the inventory that the request names.
    fn page(
        action: &Action,
        mut rows: Vec<AssistantToolRow>,
        parity: AssistantToolParity,
    ) -> Result<Outcome, HostError> {
        let Action::Inspect {
            surface,
            offset,
            inventory: expected,
        } = action;
        let bytes =
            serde_json::to_vec(&("harw.personal-uia.capabilities/v1", surface, &rows, &parity))
                .map_err(|_| HostError::Revoked)?;
        let inventory = ContentDigest::of(&bytes);
        if expected.is_some_and(|expected| expected != inventory) {
            return Ok(Outcome::Changed {});
        }
        let start = usize::from(*offset).min(rows.len());
        let end = (start + ASSISTANT_CAPABILITIES_PAGE).min(rows.len());
        let next_offset = (end < rows.len())
            .then(|| u16::try_from(end))
            .transpose()
            .map_err(|_| HostError::Revoked)?;
        rows.truncate(end);
        Ok(Outcome::View {
            surface: *surface,
            rows: rows.split_off(start),
            next_offset,
            inventory,
            parity: Some(parity),
        })
    }

    fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
        let now = Timestamp::now();
        checked <= now
            && now < until
            && SignedDuration::try_from(started.elapsed())
                .is_ok_and(|age| age < until.duration_since(checked))
    }

    struct Witness {
        source: Source,
        record: PersonalUiaRecord,
        started: Instant,
        checked: Timestamp,
        until: Timestamp,
    }

    impl AssistantNotebookWitness for Witness {
        fn while_current(
            &self,
            transmit: &mut dyn FnMut() -> Result<(), PortError>,
        ) -> Result<(), PortError> {
            // The enclosing host guard rechecks membership, epoch, catalogue
            // and device rights.
            if self.source.current().is_err()
                || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
                || !fresh(self.started, self.checked, self.until)
            {
                return Err(PortError::Revoked);
            }
            transmit()
        }
    }

    #[cfg(test)]
    mod tests {
        use harw_protocol::uia::AssistantToolAccess;

        use super::*;

        type TestResult = Result<(), Box<dyn std::error::Error>>;

        fn inspect(offset: u16, inventory: Option<ContentDigest>) -> Action {
            Action::Inspect {
                surface: Surface::Work,
                offset,
                inventory,
            }
        }

        fn tools(count: usize) -> Vec<AssistantToolRow> {
            (0..count)
                .map(|index| AssistantToolRow {
                    name: format!("tool-{index}"),
                    access: AssistantToolAccess::Direct {},
                    baseline: Some(true),
                })
                .collect()
        }

        fn parity() -> AssistantToolParity {
            AssistantToolParity {
                baseline: 250,
                available: 250,
            }
        }

        #[test]
        fn pages_cover_one_inventory_and_a_changed_one_is_refused() -> TestResult {
            let (mut offset, mut expected, mut names) = (0, None, Vec::new());
            loop {
                let Outcome::View {
                    rows,
                    next_offset,
                    inventory,
                    ..
                } = page(&inspect(offset, expected), tools(250), parity())?
                else {
                    return Err("the inventory did not change".into());
                };
                assert!(rows.len() <= ASSISTANT_CAPABILITIES_PAGE);
                assert!(expected.is_none_or(|expected| expected == inventory));
                names.extend(rows.into_iter().map(|row| row.name));
                expected = Some(inventory);
                let Some(next) = next_offset else { break };
                offset = next;
            }
            let all: Vec<String> = tools(250).into_iter().map(|row| row.name).collect();
            assert_eq!(names, all);

            // Past the end there is an empty page, never a guess.
            assert!(matches!(
                page(&inspect(300, expected), tools(250), parity())?,
                Outcome::View { rows, next_offset: None, .. } if rows.is_empty()
            ));
            assert!(matches!(
                page(&inspect(100, expected), tools(249), parity())?,
                Outcome::Changed {}
            ));
            Ok(())
        }

        #[test]
        fn a_server_without_a_work_session_offers_no_tool() -> TestResult {
            let node = NodeId::try_from_str("coordinator")?;
            let reason = UnavailableReason::WorkSessionUnavailable;
            let (rows, parity) = missing_tools(reason, &node, &[]);
            assert_eq!(parity.available, 0);
            assert_eq!(rows.len(), usize::from(parity.baseline));
            assert!(rows.iter().all(|row| {
                row.baseline == Some(true)
                    && matches!(
                        &row.access,
                        AssistantToolAccess::Unavailable {
                            reason: UnavailableReason::WorkSessionUnavailable,
                            node: Some(asked),
                            feature: None,
                        } if asked == &node
                    )
            }));
            Ok(())
        }

        #[test]
        fn a_request_tool_appears_once_and_leaves_the_coverage_alone() -> TestResult {
            let node = NodeId::try_from_str("coordinator")?;
            let reason = UnavailableReason::TurnDoesNotAllowTools;
            let offered = [ToolSpec::Function(harw_tools::FunctionToolSpec {
                name: harw_tools::ToolName::new("peer_review_0123456789ab"),
                description: "Fixture".to_owned(),
                parameters: harw_tools::JsonSchema::default(),
                strict: true,
            })];
            let (plain, expected) = missing_tools(reason, &node, &[]);
            let (rows, parity) = missing_tools(reason, &node, &offered);
            assert_eq!(
                (parity.baseline, parity.available),
                (expected.baseline, expected.available)
            );
            assert_eq!(rows.len(), plain.len() + 1);
            let direct: Vec<_> = rows
                .iter()
                .filter(|row| matches!(row.access, AssistantToolAccess::Direct {}))
                .map(|row| (row.name.as_str(), row.baseline))
                .collect();
            assert_eq!(direct, [("peer_review_0123456789ab", Some(false))]);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_types::{ModelId, ProviderId};

    #[test]
    fn missing_tools_are_listed_once_per_reason() {
        let missing = |name: &str, reason| Capability::Unavailable {
            tool: Some(harw_tools::ToolName::new(name)),
            reason,
            node: None,
            feature: None,
        };
        let capabilities = [
            missing("fs.read", UnavailableReason::ToolNotAdmitted),
            missing("shell.exec", UnavailableReason::NotConfigured),
            missing("fs.write", UnavailableReason::ToolNotAdmitted),
            Capability::OperatorOnly {
                operation: "fixture.manage",
                command: "/fixture/manage".to_owned(),
                permission: harw_types::PermissionTier::Owner,
            },
        ];
        assert_eq!(
            missing_summary(&capabilities),
            [
                "Not available, no model route is approved: shell.exec",
                "Not available, not admitted in this work session: fs.read, fs.write",
            ]
        );
        assert!(missing_summary(&[]).is_empty());
    }

    #[test]
    fn an_offered_chat_tool_is_direct_and_leaves_the_coverage_alone()
    -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("coordinator")?;
        let reason = UnavailableReason::TurnDoesNotAllowTools;
        let offered = [ToolSpec::Function(harw_tools::FunctionToolSpec {
            name: harw_tools::ToolName::new("fixture_chat_tool"),
            description: "Fixture".to_owned(),
            parameters: harw_tools::JsonSchema::default(),
            strict: true,
        })];
        let (plain, expected) = offered_inventory(reason, &node, &[]);
        let (capabilities, parity) = offered_inventory(reason, &node, &offered);
        assert_eq!(
            (parity.baseline, parity.available),
            (expected.baseline, expected.available)
        );
        assert_eq!(capabilities.len(), plain.len() + 1);
        let mut direct = 0;
        for capability in &capabilities {
            match capability {
                Capability::Direct { tool } => {
                    assert_eq!(tool.name.as_str(), "fixture_chat_tool");
                    direct += 1;
                }
                Capability::Unavailable { reason: given, .. } => assert_eq!(*given, reason),
                _ => return Err("unexpected capability".into()),
            }
        }
        assert_eq!(direct, 1);
        let [missing] = &missing_summary(&capabilities)[..] else {
            return Err("expected one reason".into());
        };
        assert!(missing.starts_with("Not available, not offered in this conversation: "));
        assert!(!missing.contains("fixture_chat_tool"));
        Ok(())
    }

    /// One provider with two models, as a configuration of its own.
    fn endpoint_config(
        port: u16,
    ) -> Result<harw_config::ResolvedConfig, Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let (providers, models) = (home.path().join("providers"), home.path().join("models"));
        std::fs::create_dir(&providers)?;
        std::fs::create_dir(&models)?;
        std::fs::write(
            providers.join("kept-provider.toml"),
            format!(
                "name = \"kept-provider\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nauth_header = \"none\"\nenabled = true\n"
            ),
        )?;
        for model in ["kept-model", "other-model"] {
            std::fs::write(
                models.join(format!("{model}.toml")),
                format!("id = {model:?}\nprovider = \"kept-provider\"\ncontext_window = 32768\n"),
            )?;
        }
        Ok(harw_config::discover_config(&[home.path().to_path_buf()])?)
    }

    #[test]
    fn admitted_work_keeps_only_a_route_that_the_owner_still_permits()
    -> Result<(), Box<dyn std::error::Error>> {
        use harw_protocol::uia::AssistantModelChoice;
        use harw_session_host::uia_catalog::PersonalUiaDeviceChoices;

        let (config, moved) = (endpoint_config(39_113)?, endpoint_config(39_114)?);
        let route = crate::personal_uia_model::model_route("kept-provider", "kept-model")?;
        let confirmed = crate::personal_uia_model::profile_destination(&config, "kept-provider")?;
        let policy = |models: &[&str], selected| -> Result<_, Box<dyn std::error::Error>> {
            Ok(PersonalUiaProfilePolicy {
                device_choices: (!models.is_empty()).then(|| PersonalUiaDeviceChoices {
                    approved_revision: std::num::NonZeroU64::MIN,
                    approved: models
                        .iter()
                        .map(|model| AssistantModelChoice {
                            provider: "kept-provider".to_owned(),
                            model: (*model).to_owned(),
                            effort: None,
                        })
                        .collect(),
                    selected,
                }),
                owner_device: DeviceId::try_from_str("phone")?,
                membership_revision: 1,
                destinations: BTreeMap::from([("kept-provider".to_owned(), confirmed)]),
            })
        };
        // Another entry of the menu is selected now.
        let menu = policy(&["kept-model", "other-model"], 1)?;
        assert!(policy_keeps(&menu, &config, &config, &route));
        let following = policy(&[], 0)?;
        assert!(policy_keeps(&following, &config, &config, &route));

        let narrowed = policy(&["other-model"], 0)?;
        assert!(!policy_keeps(&narrowed, &config, &config, &route));
        for mut policy in [menu, following] {
            assert!(!policy_keeps(&policy, &moved, &config, &route));
            assert!(!policy_keeps(&policy, &config, &moved, &route));
            assert!(!policy_keeps(&policy, &moved, &moved, &route));
            policy.destinations.clear();
            assert!(!policy_keeps(&policy, &config, &config, &route));
        }
        Ok(())
    }

    #[test]
    fn a_conversation_without_a_model_route_is_not_configured()
    -> Result<(), Box<dyn std::error::Error>> {
        let route = PersonalUiaModelRoute {
            provider: ProviderId::try_from_str("fixture-provider")?,
            model: ModelId::try_from_str("fixture-model")?,
        };
        assert_eq!(conversation_reason(None), UnavailableReason::NotConfigured);
        assert_eq!(
            conversation_reason(Some(&route)),
            UnavailableReason::TurnDoesNotAllowTools
        );
        Ok(())
    }

    #[test]
    fn work_title_shows_a_bounded_safe_name_or_stays_neutral() {
        let neutral = "Personal UIA work · session";
        assert_eq!(work_title(None, "session"), neutral);
        assert_eq!(
            work_title(Some("Sage"), "session"),
            format!("Sage · {neutral}")
        );
        for unsafe_name in ["", "  ", "a\nb", "a\u{1b}]0;b\u{7}", "a\u{202e}b"] {
            assert_eq!(work_title(Some(unsafe_name), "session"), neutral);
        }
        let long = "ä".repeat(MAX_TITLE_NAME_CHARS + 1);
        assert_eq!(
            work_title(Some(&long), "session"),
            format!("{}… · {neutral}", "ä".repeat(MAX_TITLE_NAME_CHARS))
        );
    }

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
        // The old ID-only map now names another provider. Only the reviewed
        // pair in the index can satisfy this route.
        let target = harw_config::ModelRef::new(route.provider.as_str(), route.model.as_str());
        let model = config.models.remove(route.model.as_str()).ok_or("test model")?;
        config.models.insert(
            route.model.as_str().to_owned(),
            serde_json::from_value(serde_json::json!({
                "id": route.model.as_str(), "provider": "other-provider",
            }))?,
        );
        assert!(endpoint_fingerprint(&config, &route).is_err());
        config.model_index.insert(
            target.clone(),
            harw_config::ModelEntry {
                effective: model.clone(),
                reported: model,
                own_fields: Default::default(),
                file: None,
            },
        );
        assert_eq!(original, endpoint_fingerprint(&config, &route)?);
        {
            let entry = config.model_index.get_mut(&target).ok_or("test entry")?;
            entry.effective.capabilities.tool_calling = Some(false);
        }
        assert!(endpoint_fingerprint(&config, &route).is_err());
        let entry = config.model_index.get_mut(&target).ok_or("test entry")?;
        entry.effective.capabilities.tool_calling = entry.reported.capabilities.tool_calling;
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
