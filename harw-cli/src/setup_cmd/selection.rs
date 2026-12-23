//! Only the local operator can select these three existing profile keys.
//! No role pins, permissions, identity, enrollment, routing URL, credential,
//! personal-instance setting or live controller can be written here.

pub(super) mod restore;

use std::{fs::File, os::fd::AsFd as _, path::Path};

use harw_agent_dsl::roles::AgentRoleId;
use harw_config::{ConfigSaveOutcome, ConfigWriter, ResolvedConfig, SecretRef};
use harw_fsutil::read_dir_names;
use harw_model_catalog::lifecycle;
use harw_protocol::uia::AssistantSetupProposal;
use harw_registry_defaults::ConfigAgents;
use harw_types::ContentDigest;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    flow::{Change, Evidence, Goal, PlanArgs, Review, exact},
    local::{CHANGED, INVALID, STORAGE, Site, digest, regular},
    probe,
};

const ROUTE: &str = "Kein geeignetes aktiviertes Anbieter-Modell-Paar. Kennungen und Anbindung mit harw onboard prüfen.";
const DEFINITION: &str =
    "Benannte UIA-Definition ist nicht installiert. Mit harw uia new einrichten.";

struct Endpoint {
    fingerprint: ContentDigest,
    current: bool,
    preview: Value,
    definition: Option<DefinitionImpact>,
}

struct DefinitionImpact {
    snapshot: ContentDigest,
    replaces_selection: bool,
    personal_context_on_next_start: bool,
}

fn endpoint(config: &ResolvedConfig, args: &PlanArgs) -> Result<Endpoint, String> {
    let settings = &config.harness;
    match args.goal {
        Goal::SelectUia => {
            let id = args.definition.as_deref().ok_or(DEFINITION)?;
            let agents = ConfigAgents::from_config(config).map_err(|_| DEFINITION)?;
            let definition = agents
                .executable_agents
                .get(id)
                .filter(|a| a.role() == AgentRoleId::UserInterface)
                .ok_or(DEFINITION)?;
            let name = agents
                .agent_irs
                .get(id)
                .and_then(|a| a.name.as_ref())
                .filter(|name| {
                    !name.trim().is_empty()
                        && name.len() <= 256
                        && !name.chars().any(char::is_control)
                })
                .ok_or(DEFINITION)?;
            let directory = agents.agent_definition_dirs.get(id).ok_or(DEFINITION)?;
            let meta = agents.agent_definition_meta.get(id).ok_or(DEFINITION)?;
            let personalization =
                harw_config::loader::load_uia_personalization(directory).map_err(|_| DEFINITION)?;
            let fingerprint = digest(&(
                "harw.setup.definition/v1",
                id,
                name,
                definition.snapshot_id().to_string(),
                &meta.instructions,
                &meta.delegation_targets,
                directory.as_os_str().as_encoded_bytes(),
                &personalization,
            ))?;
            Ok(Endpoint {
                fingerprint,
                current: settings.active_uia_definition.as_deref() == Some(id),
                definition: Some(DefinitionImpact {
                    snapshot: definition
                        .snapshot_id()
                        .to_string()
                        .parse()
                        .map_err(|_| DEFINITION)?,
                    replaces_selection: settings.active_uia_definition.is_some(),
                    personal_context_on_next_start: !personalization.is_empty(),
                }),
                preview: json!({"operation":"select_installed_definition","field":"active_uia_definition",
                    "replaces_selection":settings.active_uia_definition.is_some(),
                    "personal_context_on_next_start":!personalization.is_empty(),
                    "definition":id, "definition_snapshot":fingerprint,"activation":"next_start",
                    "creates_personal_instance":false, "device_grants":false, "network":false}),
            })
        }
        Goal::SelectModel | Goal::CheckProvider => {
            let (provider, model) = args.model_ids()?;
            let entry = config
                .providers
                .get(provider)
                .filter(|p| {
                    p.enabled
                        && p.name == provider
                        && p.api_key.is_none()
                        && p.validate().is_ok()
                        && !matches!(p.auth, Some(SecretRef::FileJson { .. }))
                        && matches!(
                            p.api.as_str(),
                            "openai-chat" | "openai-responses" | "ollama" | "anthropic-messages"
                        )
                        && (p.api != "anthropic-messages" || p.auth.is_some())
                })
                .ok_or(ROUTE)?;
            let selected = config
                .models
                .get(model)
                .filter(|m| m.id == model && m.provider == provider && m.validate().is_ok())
                .ok_or(ROUTE)?;
            if config
                .auth
                .credential_pool
                .get(provider)
                .is_some_and(|pool| !pool.is_empty())
            {
                return Err(
                    "Diese Route hat Ersatz-Zugangsdaten. Die native Anbieterauswahl verwenden."
                        .into(),
                );
            }
            let deprecated =
                lifecycle::enforce_explicit(provider, model, lifecycle::OffsetDateTime::now_utc())
                    .map_err(|_| ROUTE)?
                    .is_some();
            let url = probe::destination(entry)?;
            let check = args.goal == Goal::CheckProvider;
            if check {
                probe::check_transport(entry)?;
            }
            // Sort nested maps as well. A new process gets a new HashMap seed.
            let mut descriptor = serde_json::to_value(entry).map_err(|_| INVALID)?;
            descriptor.sort_all_objects();
            let fingerprint = digest(&(
                "harw.setup.model/v1",
                provider,
                selected,
                descriptor,
                url.url.as_str(),
                deprecated,
                &settings.uia_model,
                &settings.uia_provider,
                &config.auth.kek,
                &config.infrastructure,
            ))?;
            let current = settings.default_provider.as_deref() == Some(provider)
                && settings.default_model.as_deref() == Some(model);
            Ok(Endpoint {
                fingerprint,
                current,
                definition: None,
                preview: json!({
                    "operation":if check {"provider_models_get"} else {"select_profile_defaults"},
                    "default_provider":provider, "default_model":model,
                    "replaces_selection":!check && (settings.default_provider.is_some() || settings.default_model.is_some()),
                    "origin":url.url.origin().ascii_serialization(), "endpoint_revision":fingerprint,
                    "local_memory":"unchanged", "sync_grants":false,
                    "remote_processor":!url.local,"requires_configured_credential":entry.auth.is_some(),
                    "scheduled_requests":0,"model_calls":0,"deprecated":deprecated,
                    "impact":if check {"single_bounded_model_list_request"} else {"future_unpinned_roles_and_profile_defaults"},
                    "sends_credential":check && entry.auth.is_some(),
                    "provider_requests":u8::from(check),"response_limit":if check {probe::BODY_LIMIT} else {0},
                    "timeout_seconds":if check {probe::TIMEOUT} else {0},
                    "live_reload":false,"existing_jobs_restarted":false,
                }),
            })
        }
        _ => Err(INVALID.into()),
    }
}

/// The configured pairs which a model step would accept, sorted, with the
/// selected one marked. True when there are more than `limit`.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(super) fn routes(config: &ResolvedConfig, limit: usize) -> (Vec<(String, String, bool)>, bool) {
    let mut pairs: Vec<(&str, &str)> = config
        .models
        .iter()
        .map(|(id, entry)| (entry.provider.as_str(), id.as_str()))
        .collect();
    pairs.sort_unstable();
    let mut routes: Vec<_> = pairs
        .into_iter()
        .filter_map(|(provider, model)| {
            let args = PlanArgs {
                provider: Some(provider.to_owned()),
                model: Some(model.to_owned()),
                ..PlanArgs::new(Goal::SelectModel)
            };
            args.validate().ok()?;
            let route = endpoint(config, &args).ok()?;
            Some((provider.to_owned(), model.to_owned(), route.current))
        })
        .take(limit.saturating_add(1))
        .collect();
    let truncated = routes.len() > limit;
    routes.truncate(limit);
    (routes, truncated)
}

fn fields(args: &PlanArgs) -> Result<Vec<(&'static str, &str)>, String> {
    match args.goal {
        Goal::SelectModel => {
            let (provider, model) = args.model_ids()?;
            Ok(vec![
                ("default_provider", provider),
                ("default_model", model),
            ])
        }
        Goal::SelectUia => Ok(vec![(
            "active_uia_definition",
            args.definition.as_deref().ok_or(DEFINITION)?,
        )]),
        _ => Err(INVALID.into()),
    }
}

fn candidate(document: &str, args: &PlanArgs) -> Result<Zeroizing<String>, String> {
    let mut doc: toml_edit::DocumentMut = document.parse().map_err(|_| INVALID)?;
    for (field, value) in fields(args)? {
        let mut new = toml_edit::value(value);
        let table = doc.as_table_mut();
        if let Some(old) = table.get_mut(field) {
            let decor = old.as_value().ok_or(INVALID)?.decor().clone();
            *new.as_value_mut().ok_or(INVALID)?.decor_mut() = decor;
            *old = new;
        } else {
            table.insert(field, new);
        }
    }
    Ok(Zeroizing::new(doc.to_string()))
}

fn fingerprint(
    site: &Site,
    root: &File,
    document: &str,
    endpoint: &Endpoint,
) -> Result<ContentDigest, String> {
    digest(&(site.revision(root, document)?, endpoint.fingerprint))
}

pub(super) fn loaded_revision(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    config: &ResolvedConfig,
    document: &str,
) -> Result<ContentDigest, String> {
    fingerprint(site, root, document, &endpoint(config, args)?)
}

pub(super) fn prepare(site: &Site, root: &File, args: &PlanArgs) -> Result<Change, String> {
    Ok(inspect(site, root, args)?.0)
}

fn inspect(
    site: &Site,
    root: &File,
    args: &PlanArgs,
) -> Result<(Change, Option<DefinitionImpact>), String> {
    let document = site.document(root)?;
    let config = site.resolve(&document)?;
    let dest = endpoint(&config, args)?;
    let before = fingerprint(site, root, &document, &dest)?;
    if args.goal == Goal::CheckProvider {
        return Ok((Change::check(before, dest.preview), None));
    }
    let rendered = if dest.current {
        document
    } else {
        candidate(&document, args)?
    };
    let composed = site.resolve(&rendered)?;
    ConfigAgents::from_config_validated(&composed).map_err(|_| INVALID)?;
    let proposed = endpoint(&composed, args)?;
    if !proposed.current || proposed.fingerprint != dest.fingerprint {
        return Err(CHANGED.into());
    }
    Ok((
        Change {
            before,
            after: Some(fingerprint(site, root, &rendered, &proposed)?),
            satisfied: dest.current,
            preview: dest.preview,
        },
        dest.definition,
    ))
}

/// Reuse the full installed-definition and resulting configuration checks.
/// The UIA can present a comparison key, never a nonce or an effect approval.
pub(super) fn proposal(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    expires: i64,
) -> Result<(Change, AssistantSetupProposal, ContentDigest), String> {
    args.validate()?;
    if args.goal != Goal::SelectUia {
        return Err(CHANGED.into());
    }
    let (change, impact) = inspect(site, root, args)?;
    let impact = impact.ok_or(CHANGED)?;
    if change.satisfied {
        return Err("Diese UIA ist bereits als Profilstandard ausgewählt.".into());
    }
    let reference = digest(&(
        "harw.setup.select-uia.proposal/v1",
        site.scope,
        super::local::Identity::read(root)?,
        &args.definition,
        impact.snapshot,
        change.before,
        change.after.ok_or(CHANGED)?,
        impact.replaces_selection,
        impact.personal_context_on_next_start,
        expires,
    ))?;
    let proposal = AssistantSetupProposal::SelectUia {
        reference,
        expires_at: jiff::Timestamp::from_second(expires).map_err(|_| CHANGED)?,
        replaces_selection: impact.replaces_selection,
        personal_context_on_next_start: impact.personal_context_on_next_start,
    };
    Ok((change, proposal, impact.snapshot))
}

/// ConfigWriter owns lock and backup rotation. Validate its auxiliary entries
/// too. In particular a preexisting symbolic link must not become a lock or
/// a backup destination.
fn check_files(dir: &File) -> Result<(), String> {
    for name in read_dir_names(dir.as_fd()).map_err(|_| STORAGE)? {
        let Some(name) = name.to_str() else { continue };
        if name == "config.toml"
            || name == "config.toml.lock"
            || name.starts_with("config.toml.bak.")
        {
            regular(dir, Path::new(name))?;
            if name
                .strip_prefix("config.toml.bak.")
                .is_some_and(|v| v.parse::<u32>() == Ok(u32::MAX))
            {
                return Err(STORAGE.into());
            }
        }
    }
    Ok(())
}

pub(super) fn verified(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    review: &Review,
) -> Result<Evidence, String> {
    site.fence(review.root.ok_or(CHANGED)?)?;
    let live = prepare(site, root, args)?;
    if !live.satisfied || Some(live.before) != review.after {
        return Err(CHANGED.into());
    }
    match args.goal {
        Goal::SelectModel => Ok(Evidence::ProfileModelSelected),
        Goal::SelectUia => Ok(Evidence::ProfileUiaSelected),
        _ => Err(INVALID.into()),
    }
}

pub(super) fn apply(
    site: &Site,
    root: &File,
    args: &PlanArgs,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    exact(site, args, review, deadline)?;
    if review.satisfied {
        return verified(site, root, args, review);
    }
    check_files(&site.profile_dir(root)?)?;
    let mut writer =
        ConfigWriter::open_locked(&site.profile.join("config.toml")).map_err(|_| STORAGE)?;
    exact(site, args, review, deadline)?;
    let document = site.document(root)?;
    if writer.document() != *document {
        return Err(CHANGED.into());
    }
    for (field, value) in fields(args)? {
        writer
            .set_value(field, toml_edit::value(value))
            .map_err(|_| INVALID)?;
    }
    let rendered = Zeroizing::new(writer.document());
    if rendered.as_str() != candidate(&document, args)?.as_str() {
        return Err(CHANGED.into());
    }
    let composed = site.resolve(&rendered)?;
    ConfigAgents::from_config_validated(&composed).map_err(|_| INVALID)?;
    let dest = endpoint(&composed, args)?;
    if !dest.current || Some(fingerprint(site, root, &rendered, &dest)?) != review.after {
        return Err(CHANGED.into());
    }
    check_files(&site.profile_dir(root)?)?;
    exact(site, args, review, deadline)?;
    match writer.save_with_outcome().map_err(|_| CHANGED)? {
        ConfigSaveOutcome::Committed => verified(site, root, args, review),
        ConfigSaveOutcome::DurabilityUncertain(_) => Err(STORAGE.into()),
    }
}
