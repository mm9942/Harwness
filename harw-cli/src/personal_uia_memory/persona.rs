//! Local owner preview and CAS for the exact compiled persona projection.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use harw_core::turn_loop::PersonalTurnPurpose;
use harw_runtime::{
    EntryKind,
    personal_persona::{PersonalPersonaProjection, PreferenceScope},
};
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};
use serde_json::{Value, json};

use super::*;
use crate::personal_uia_persona;

#[derive(Args, Debug)]
pub(crate) struct PersonaArgs {
    /// Existing enrolled device allowed to request the Persona projection.
    #[arg(long)]
    device: String,
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    action: PersonaAction,
}

#[derive(Subcommand, Debug)]
enum PersonaAction {
    /// Show the installed definition and its effective Persona revision.
    Show,
    /// Review preferences, approved work evidence and per-field learning policy.
    Learning(personal_uia_persona::learning::LearningArgs),
    /// Preview or confirm a bounded JSON edit to the current Persona.
    Edit {
        #[arg(long)]
        patch: PathBuf,
        /// Current Discover viewers can see the new effective name.
        #[arg(long)]
        allow_discover_readership: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or confirm restoration of a previous descriptive revision.
    Restore {
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        allow_discover_readership: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or grant the exact compiled Persona fields for a named processor.
    Grant {
        /// converse, explain, explore-idea, draft or plan. Fact combinations use converse only.
        #[arg(long, default_value = "converse", value_parser = personal_uia_persona::learning::parse::<PreferenceScope>)]
        purpose: PreferenceScope,
        #[arg(long)]
        expires_at: String,
        /// The provider may receive the fields and repeat them in canonical replies.
        #[arg(long)]
        allow_canonical_readership: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or revoke future Persona disclosure for this device and instance.
    Revoke {
        #[arg(long)]
        confirm: Option<String>,
    },
}

pub(crate) fn run(global: &GlobalArgs, args: PersonaArgs) -> Result<(), String> {
    let value = run_json(global, args)?;
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, value)
}

pub(crate) fn run_json(global: &GlobalArgs, args: PersonaArgs) -> Result<Value, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_deref()
        .is_some_and(|requested| requested != profile)
    {
        return Err("Die Persona-Verwaltung verwendet das vom Gateway gewählte Profil.".into());
    }
    let device = DeviceId::try_from_str(&args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, args.instance.as_deref()))?;
    if target.profile_name() != profile {
        return Err("Das aktive Gateway-Profil hat sich geändert.".into());
    }
    use crate::personal_uia_persona::{Edit, apply};
    let (expiry, confirmation, purpose) = match &args.action {
        PersonaAction::Learning(learning) => {
            if args.instance.is_none() {
                return Err("Für Lernen ist eine genaue --instance erforderlich.".into());
            }
            return personal_uia_persona::learning::run(
                &home,
                std::sync::Arc::new(target),
                learning,
                &runtime,
            );
        }
        PersonaAction::Show => return apply(&home, &target, Edit::Show, false, None),
        PersonaAction::Edit {
            patch,
            allow_discover_readership,
            confirm,
        } => {
            let patch = Edit::read_patch(patch)?;
            return apply(
                &home,
                &target,
                patch,
                *allow_discover_readership,
                confirm.as_deref(),
            );
        }
        PersonaAction::Restore {
            revision,
            allow_discover_readership,
            confirm,
        } => {
            return apply(
                &home,
                &target,
                Edit::Restore(*revision),
                *allow_discover_readership,
                confirm.as_deref(),
            );
        }
        PersonaAction::Grant {
            purpose,
            expires_at,
            allow_canonical_readership,
            confirm,
        } => {
            if !allow_canonical_readership {
                return Err("Bestätige die Leserschaft des kanonischen Gesprächs mit --allow-canonical-readership.".into());
            }
            let expiry = expires_at
                .parse::<Timestamp>()
                .map_err(|_| "Gib einen absoluten RFC-3339-Ablaufzeitpunkt mit Zeitzone an.")?;
            let purpose = match purpose {
                PreferenceScope::Converse => PersonalTurnPurpose::Converse,
                PreferenceScope::Plan => PersonalTurnPurpose::Plan,
                PreferenceScope::Explain => PersonalTurnPurpose::Explain,
                PreferenceScope::ExploreIdea => PersonalTurnPurpose::ExploreIdea,
                PreferenceScope::Draft => PersonalTurnPurpose::Draft,
                PreferenceScope::Instance => {
                    return Err("Wähle einen konkreten Gesprächszweck.".into());
                }
            };
            (Some(expiry), confirm.as_deref(), purpose)
        }
        PersonaAction::Revoke { confirm } => {
            (None, confirm.as_deref(), PersonalTurnPurpose::Converse)
        }
    };
    target.with_current_work_directory(|directory, catalog| {
        let projection = expiry.map(|_| installed_projection(&home, &target, directory, catalog, purpose)).transpose()?;
        let grant = expiry.zip(projection.as_ref()).map(|(expires_at, (projection, processor, snapshot))| {
            Ok::<_, HostError>(GrantInput {
                body: None,
                processor_route: Some(processor.clone()),
                digest: personal_uia_persona::purpose_disclosure_digest(
                    purpose, snapshot.revision, projection.digest().map_err(|_| HostError::NotFound)?,
                ),
                expires_at,
                result_source: None,
                allow_corrections: false,
            })
        }).transpose()?;
        let reviewed = || review(&target, directory, catalog, &home, PERSONA_DISCLOSURE_SLOT,
            grant.as_ref(), confirmation);
        let report = match projection.as_ref() {
            Some((_, _, snapshot)) => {
                personal_uia_persona::with_current_snapshot(directory, catalog, snapshot, reviewed)?
            }
            None => reviewed()?,
        };
        Ok(json!({
            "state": report.state,
            "action": report.action,
            "instance": report.instance,
            "device": report.device,
            "projection": if report.state == "preview" { projection.as_ref().map(|(fields, _, _)| fields) } else { None },
            "processor_route": projection.as_ref().map(|(_, route, _)| route),
            "persona_revision": projection.as_ref().map(|(_, _, snapshot)| snapshot.revision),
            "disclosure_digest": report.fact_digest,
            "revision": report.revision,
            "expires_at": report.expires_at,
            "allow_canonical_readership": report.allow_canonical_readership,
            "model_route": report.model_route,
            "confirmation": report.confirmation,
            "purpose": PreferenceScope::from(purpose), "request": match purpose {
                PersonalTurnPurpose::Converse => "/persona <Nachricht>",
                PersonalTurnPurpose::Plan => "/persona --purpose=plan <Nachricht>",
                PersonalTurnPurpose::Draft => "/persona --purpose=draft <Nachricht>",
                PersonalTurnPurpose::Explain => "/persona --purpose=explain <Nachricht>",
                PersonalTurnPurpose::ExploreIdea => "/persona --purpose=explore-idea <Nachricht>",
            },
        }))
    }).map_err(|error| error.to_string())
}

pub(crate) fn installed_base(
    home: &Path,
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<(PersonalPersonaProjection, harw_config::ResolvedConfig), HostError> {
    installed_profile_base(home, target.profile_name(), record)
}

pub(crate) fn installed_profile_base(
    home: &Path,
    profile_name: &str,
    record: &PersonalUiaRecord,
) -> Result<(PersonalPersonaProjection, harw_config::ResolvedConfig), HostError> {
    let profile = harw_home::profile_dir(home, profile_name).map_err(|_| HostError::NotFound)?;
    let principal = Principal::trusted_ingress(
        PrincipalKind::Operation,
        "personal-uia-coordinator",
        IngressSurface::Gateway,
        PermissionTier::Observer,
    );
    let mut spec =
        crate::runtime_entry::runtime_spec(EntryKind::OneShot, home, &profile, principal);
    spec.embedded = None;
    let (config, definitions, _) =
        harw_runtime::load_config_with_agents(&spec).map_err(|_| HostError::NotFound)?;
    let definition = definitions
        .executable_agents
        .get(&record.definition.id)
        .ok_or(HostError::NotFound)?;
    let fields = PersonalPersonaProjection::from_catalog_definition(&record.definition, definition)
        .map_err(|_| HostError::NotFound)?;
    Ok((fields, config))
}

fn installed_projection(
    home: &Path,
    target: &Target,
    directory: &std::fs::File,
    record: &PersonalUiaRecord,
    purpose: PersonalTurnPurpose,
) -> Result<
    (
        PersonalPersonaProjection,
        String,
        personal_uia_persona::Snapshot,
    ),
    HostError,
> {
    record.require_active()?;
    let (base, config) = installed_base(home, target, record)?;
    let current = personal_uia_persona::current(directory, record)?;
    let fields = base
        .at(&current.fields, purpose.into(), Timestamp::now())
        .map_err(|_| HostError::NotFound)?;
    let route = record.model_route.as_ref().ok_or(HostError::NotFound)?;
    let processor = processor_route_for_config(
        &config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::NotFound)?;
    Ok((fields, processor, current))
}
