//! Local owner preview and CAS for the exact compiled persona projection.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use clap::{Args, Subcommand};
use harw_core::turn_loop::PersonalTurnPurpose;
use harw_runtime::{
    EntryKind,
    personal_persona::{PersonalPersonaProjection, PreferenceScope},
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};
use serde_json::{Value, json};

use super::*;
use crate::{
    output::OutputFormat,
    personal_uia_context::{ContextField, StandingContext},
    personal_uia_grant::active_device,
    personal_uia_persona,
    personal_uia_persona::remote_editor,
};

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
    /// List stored revisions with field differences, source, time and receipt.
    History {
        /// Continue with revisions older than this one, as shown by the previous page.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        before: Option<u64>,
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=50))]
        limit: u16,
    },
    /// Review preferences, approved work evidence and per-field learning policy.
    Learning(personal_uia_persona::learning::LearningArgs),
    /// Compare answers of the current and a proposed Persona on approved examples.
    /// Changes no Persona. Needs --instance.
    Evaluate(personal_uia_persona::evaluation::EvaluationArgs),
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
    /// Write the current Persona as TOML, without learned values, memories, grants or keys.
    Export {
        /// Create this private file instead of printing the TOML. An existing file is never replaced.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Preview or confirm an import from an exported TOML file or from Persona documents.
    /// Text without a matching field is shown and never stored.
    Import {
        /// File written by export.
        #[arg(long, conflicts_with_all = ["identity", "personality", "user"])]
        toml: Option<PathBuf>,
        /// Read known headings of an identity.md file.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Read known headings of a Personality.md file.
        #[arg(long)]
        personality: Option<PathBuf>,
        /// Read the user's name from a USER.md file.
        #[arg(long)]
        user: Option<PathBuf>,
        /// Current Discover viewers can see the new effective name.
        #[arg(long)]
        allow_discover_readership: bool,
        /// Store exactly the previewed import.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or change whether this Owner device can edit the Persona remotely.
    /// The right lasts until it is withdrawn or the device grant ends. Needs --instance.
    RemoteEdit {
        /// Allow previews and changes from the device, or withdraw that right.
        #[arg(long, value_enum)]
        access: remote_editor::Access,
        /// Confirm the exact preview.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or grant the exact compiled Persona fields for a named processor.
    Grant {
        /// converse, explain, explore-idea, draft or plan. Fact combinations use converse only.
        #[arg(long, default_value = "converse", conflicts_with = "until_revoked", value_parser = personal_uia_persona::learning::parse::<PreferenceScope>)]
        purpose: PreferenceScope,
        /// Absolute RFC 3339 end. Without it, the approval of an Owner device lasts until its
        /// device grant ends. Other devices need a time within 24 hours.
        #[arg(long, conflicts_with = "until_revoked")]
        expires_at: Option<String>,
        /// Use the Persona in every message from this device until the approval is revoked.
        /// Later revisions of the approved field categories are covered. Needs --instance.
        #[arg(long, requires = "purposes")]
        until_revoked: bool,
        /// Comma-separated purposes of the standing approval, for example converse,explain,plan.
        #[arg(long, value_delimiter = ',', requires = "until_revoked", conflicts_with = "expires_at", value_parser = personal_uia_persona::learning::parse::<PreferenceScope>)]
        purposes: Vec<PreferenceScope>,
        /// Also disclose accepted lessons from verified work in plan and draft messages.
        /// Covers lessons that are accepted later.
        #[arg(long, requires = "until_revoked")]
        include_lessons: bool,
        /// Also disclose accepted notes of these fields, comma-separated names from
        /// `learning note fields`. Only notes marked with --share-with-model. Covers notes that
        /// are accepted later. Lessons need --include-lessons.
        #[arg(long, value_delimiter = ',', requires = "until_revoked")]
        include_notes: Vec<String>,
        /// The provider may receive the fields and repeat them in canonical replies.
        #[arg(long)]
        allow_canonical_readership: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or revoke future Persona disclosure for this device and instance.
    /// Covers the timed and the standing approval, not the working context.
    Revoke {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Show, grant or revoke the current work that every message from this device sends to the
    /// model. Separate from any Persona approval. Needs --instance.
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },
}

#[derive(Subcommand, Debug)]
enum ContextAction {
    /// Show whether the approval is on, off, outdated, revoked or missing.
    Show,
    /// Preview or grant the named kinds until revoked. Every source keeps its own release.
    Grant {
        /// Comma-separated kinds, for example goals,agenda,questions,work.
        #[arg(long, value_enum, value_delimiter = ',', required = true)]
        fields: Vec<ContextField>,
        /// The provider may receive the data and repeat it in canonical replies.
        #[arg(long)]
        allow_canonical_readership: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Preview or revoke the approval.
    Revoke {
        #[arg(long)]
        confirm: Option<String>,
    },
}

/// A change of the approval for a single purpose. A grant without a date lasts
/// as long as the device grant and is never a withdrawal.
#[derive(Clone, Copy)]
enum SingleApproval {
    Grant(Option<Timestamp>),
    Revoke,
}

pub(crate) fn run(global: &GlobalArgs, args: PersonaArgs) -> Result<(), String> {
    if let PersonaAction::History { before, limit } = &args.action {
        let (home, _runtime, target) = open(global, &args)?;
        let page = personal_uia_persona::history(&target, *before, usize::from(*limit))?;
        // An unreadable language setting must not break machine output.
        let text = match global.output() {
            OutputFormat::Text => page.text(crate::onboarding::setup_language(&home)?),
            OutputFormat::Json => String::new(),
        };
        let value = serde_json::to_value(&page).map_err(|error| error.to_string())?;
        return Printer::new(global.output()).value(&text, value);
    }
    if let PersonaAction::Export { output } = &args.action {
        let (home, _runtime, target) = open(global, &args)?;
        let value = personal_uia_persona::export(&home, &target)?;
        let value = write_export(&home, value, output.as_deref())?;
        if matches!(global.output(), OutputFormat::Json) {
            return Printer::new(global.output()).value("", value);
        }
        let omitted = omitted_text(language(&home), &value);
        return match output {
            // The TOML stays clean, so the note goes to the other stream.
            None => {
                for line in &omitted {
                    eprintln!("{line}");
                }
                let toml = value["toml"].as_str().unwrap_or_default();
                Printer::new(global.output()).value(toml, Value::Null)
            }
            Some(path) => {
                let written = tr_args_for(
                    language(&home),
                    "personal.persona_export_written",
                    "Persona exported to {path}",
                    &[("path", &path.display().to_string())],
                );
                let text = std::iter::once(written)
                    .chain(omitted)
                    .collect::<Vec<_>>()
                    .join("\n");
                Printer::new(global.output()).value(&text, Value::Null)
            }
        };
    }
    let value = run_json(global, args)?;
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, value)
}

/// Create the requested file with the exported text. An existing file, also a
/// link, stays untouched.
fn write_export(home: &Path, mut value: Value, output: Option<&Path>) -> Result<Value, String> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let Some(path) = output else {
        return Ok(value);
    };
    let failed = |_| {
        tr_for(
            language(home),
            "personal.persona_export_failed",
            "The export file could not be created. An existing file is never replaced.",
        )
        .to_owned()
    };
    let toml = value["toml"].as_str().unwrap_or_default();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(failed)?;
    file.write_all(toml.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(failed)?;
    value["output"] = json!(path.display().to_string());
    Ok(value)
}

/// One line for each reason why a field is not part of the export.
fn omitted_text(language: harw_config::UiLanguage, value: &Value) -> Vec<String> {
    [
        (
            "omitted_learned",
            "personal.persona_export_omitted_learned",
            "Not exported because the value was learned here: {fields}",
        ),
        (
            "omitted_empty",
            "personal.persona_export_omitted_empty",
            "Not exported because the list is empty on purpose: {fields}",
        ),
    ]
    .into_iter()
    .filter_map(|(member, key, english)| {
        let fields: Vec<&str> = value[member]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!fields.is_empty())
            .then(|| tr_args_for(language, key, english, &[("fields", &fields.join(", "))]))
    })
    .collect()
}

/// The runtime outlives the target it opened.
fn open(
    global: &GlobalArgs,
    args: &PersonaArgs,
) -> Result<(PathBuf, tokio::runtime::Runtime, Target), String> {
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
    Ok((home, runtime, target))
}

pub(crate) fn run_json(global: &GlobalArgs, args: PersonaArgs) -> Result<Value, String> {
    let (home, runtime, target) = open(global, &args)?;
    use crate::personal_uia_persona::{Edit, Import, apply};
    let (change, confirmation, purpose) = match &args.action {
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
        PersonaAction::Evaluate(evaluation) => {
            if args.instance.is_none() {
                return Err(tr_for(
                    language(&home),
                    "personal.persona_evaluation_instance",
                    "Comparing Personas needs an exact --instance.",
                )
                .into());
            }
            return personal_uia_persona::evaluation::run(
                &home,
                std::sync::Arc::new(target),
                evaluation,
                &runtime,
            );
        }
        PersonaAction::Show => return personal_uia_persona::show(&home, &target),
        PersonaAction::Export { output } => {
            let value = personal_uia_persona::export(&home, &target)?;
            return write_export(&home, value, output.as_deref());
        }
        PersonaAction::Import {
            toml,
            identity,
            personality,
            user,
            allow_discover_readership,
            confirm,
        } => {
            let import = Import::read(
                language(&home),
                toml.as_deref(),
                [identity.as_deref(), personality.as_deref(), user.as_deref()],
            )?;
            return apply(
                &home,
                &target,
                Edit::Import(import),
                *allow_discover_readership,
                confirm.as_deref(),
            );
        }
        PersonaAction::RemoteEdit { access, confirm } => {
            if args.instance.is_none() {
                return Err(tr_for(
                    language(&home),
                    "personal.persona_remote_instance",
                    "Remote editing of the Persona needs an exact --instance.",
                )
                .into());
            }
            return remote_editor::manage(&home, &target, *access, confirm.as_deref());
        }
        PersonaAction::Context { action } => {
            if args.instance.is_none() {
                return Err(tr_for(
                    language(&home),
                    "personal.context_instance",
                    "The working context approval needs an exact --instance.",
                )
                .into());
            }
            return match action {
                ContextAction::Show => show_context(&home, &target),
                ContextAction::Grant {
                    fields,
                    allow_canonical_readership,
                    confirm,
                } => {
                    if !allow_canonical_readership {
                        return Err(tr_for(
                            language(&home),
                            "personal.context_readership",
                            "Confirm the readers of the canonical conversation with --allow-canonical-readership.",
                        )
                        .into());
                    }
                    let fields = fields.iter().copied().collect();
                    grant_context(&home, &target, fields, confirm.as_deref())
                }
                ContextAction::Revoke { confirm } => revoke_context(&target, confirm.as_deref()),
            };
        }
        PersonaAction::History { before, limit } => {
            let page = personal_uia_persona::history(&target, *before, usize::from(*limit))?;
            return serde_json::to_value(page).map_err(|error| error.to_string());
        }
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
            until_revoked,
            purposes,
            include_lessons,
            include_notes,
            allow_canonical_readership,
            confirm,
        } => {
            if !allow_canonical_readership {
                return Err("Bestätige die Leserschaft des kanonischen Gesprächs mit --allow-canonical-readership.".into());
            }
            if *until_revoked {
                if args.instance.is_none() {
                    return Err(tr_for(
                        language(&home),
                        "personal.persona_standing_instance",
                        "A standing persona approval needs an exact --instance.",
                    )
                    .into());
                }
                if purposes.contains(&PreferenceScope::Instance) {
                    return Err("Wähle einen konkreten Gesprächszweck.".into());
                }
                let purposes = purposes.iter().copied().collect();
                return grant_standing(
                    &home,
                    &target,
                    purposes,
                    *include_lessons,
                    include_notes.iter().cloned().collect(),
                    confirm.as_deref(),
                );
            }
            let expiry = expires_at
                .as_deref()
                .map(str::parse::<Timestamp>)
                .transpose()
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
            (SingleApproval::Grant(expiry), confirm.as_deref(), purpose)
        }
        PersonaAction::Revoke { confirm } => (
            SingleApproval::Revoke,
            confirm.as_deref(),
            PersonalTurnPurpose::Converse,
        ),
    };
    target.with_current_work_directory(|directory, catalog| {
        // An unreadable standing row authorizes nothing. It must not keep the
        // owner from revoking the timed approval.
        if matches!(change, SingleApproval::Revoke)
            && let Ok(Some(standing)) = storage::load_standing(directory, &target.member().device)
            && !standing.revoked
        {
            return revoke_all(&home, &target, directory, catalog, &standing, confirmation);
        }
        let requested = match change {
            SingleApproval::Grant(expires_at) => Some((
                expires_at,
                installed_projection(&home, &target, directory, catalog, purpose)?,
            )),
            SingleApproval::Revoke => None,
        };
        let projection = requested.as_ref().map(|(_, projection)| projection);
        let grant = requested.as_ref().map(|(expires_at, (projection, processor, snapshot))| {
            Ok::<_, HostError>(GrantInput {
                body: None,
                processor_route: Some(processor.clone()),
                digest: personal_uia_persona::purpose_disclosure_digest(
                    purpose, snapshot.revision, projection.digest().map_err(|_| HostError::NotFound)?,
                ),
                expires_at: *expires_at,
                result_source: None,
                allow_corrections: false,
            })
        }).transpose()?;
        let reviewed = || review(&target, directory, catalog, &home, PERSONA_DISCLOSURE_SLOT,
            grant.as_ref(), confirmation);
        let report = match projection {
            Some((_, _, snapshot)) => {
                personal_uia_persona::with_current_snapshot(directory, catalog, snapshot, reviewed)?
            }
            None => reviewed()?,
        };
        let row = json!({
            "state": report.state,
            "action": report.action,
            "instance": report.instance,
            "device": report.device,
            "projection": if report.state == "preview" { projection.map(|(fields, _, _)| fields) } else { None },
            "processor_route": projection.map(|(_, route, _)| route),
            "persona_revision": projection.map(|(_, _, snapshot)| snapshot.revision),
            "disclosure_digest": report.fact_digest,
            "revision": report.revision,
            "allow_canonical_readership": report.allow_canonical_readership,
            "model_route": report.model_route,
            "confirmation": report.confirmation,
            "purpose": PreferenceScope::from(purpose), "request": match purpose {
                PersonalTurnPurpose::Converse => "/persona <Nachricht>",
                PersonalTurnPurpose::Plan => "/persona --purpose=plan <Nachricht>",
                PersonalTurnPurpose::Draft => "/persona --purpose=draft <Nachricht>",
                PersonalTurnPurpose::Explain => "/persona --purpose=explain <Nachricht>",
                PersonalTurnPurpose::ExploreIdea => "/persona --purpose=explore-idea <Nachricht>",
                // Not selectable here.
                PersonalTurnPurpose::Setup => "/setup <Frage>",
            },
        });
        Ok(with_term(row, report.term.0))
    }).map_err(|error| error.to_string())
}

/// The messages of a grant must not depend on a readable language setting.
fn language(home: &Path) -> harw_config::UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or(harw_config::UiLanguage::English)
}

/// Preview or confirm the approval that ordinary messages use until it is
/// revoked. It covers the categories shown here and none that appear later. A
/// new grant replaces the whole set, so leaving out the notes withdraws them.
fn grant_standing(
    home: &Path,
    target: &Target,
    purposes: BTreeSet<PreferenceScope>,
    include_lessons: bool,
    notes: BTreeSet<String>,
    confirmation: Option<&str>,
) -> Result<Value, String> {
    target
        .with_current_work_directory(|directory, catalog| {
            let member = target.member();
            if active_device(target.remote_dir(), member)?.tier != PermissionTier::Owner {
                return Err(HostError::Denied(
                    tr_for(
                        language(home),
                        "personal.persona_standing_owner",
                        "A standing persona approval needs an active owner device.",
                    )
                    .into(),
                ));
            }
            catalog.require_active()?;
            if !personal_uia_persona::learning::lessons::approved_fields().is_disjoint(&notes) {
                return Err(HostError::Denied(
                    tr_for(
                        language(home),
                        "personal.persona_standing_lessons",
                        "Lessons have their own option. Use --include-lessons instead of naming lessons_learned in --include-notes.",
                    )
                    .into(),
                ));
            }
            if !personal_uia_persona::learning::note_fields_exist(directory, catalog, &notes)? {
                return Err(HostError::Denied(
                    tr_for(
                        language(home),
                        "personal.note_field_unknown",
                        "This note field does not exist.",
                    )
                    .into(),
                ));
            }
            let (base, config) = installed_base(home, target, catalog)?;
            let snapshot = personal_uia_persona::current(directory, catalog)?;
            let now = Timestamp::now();
            let mut projections = BTreeMap::new();
            let mut fields = BTreeSet::new();
            let mut digests = Vec::new();
            for scope in &purposes {
                let projection = base
                    .at(&snapshot.fields, *scope, now)
                    .map_err(|_| HostError::NotFound)?;
                fields.extend(
                    projection
                        .disclosed_fields()
                        .map_err(|_| HostError::NotFound)?,
                );
                digests.push((
                    *scope,
                    projection.digest().map_err(|_| HostError::NotFound)?,
                ));
                projections.insert(*scope, projection);
            }
            if include_lessons {
                fields.extend(personal_uia_persona::learning::lessons::approved_fields());
            }
            fields.extend(notes);
            let processor = installed_processor(&config, catalog)?;
            let send = target.current_send_grant()?;
            let current = storage::load_standing(directory, &member.device)?;
            let next = StandingPersona::grant(
                catalog,
                member,
                processor.clone(),
                purposes,
                fields,
                next_standing_revision(current.as_ref().map(|row| row.revision))?,
            )?;
            let token = standing_token(
                PERSONA_TOKEN,
                target,
                catalog,
                current.as_ref(),
                &next,
                &(snapshot.revision, digests),
            )?;
            if let Some(confirmation) = confirmation {
                if confirmation != token {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                personal_uia_persona::with_current_snapshot(directory, catalog, &snapshot, || {
                    target.with_current_recall_grant(&send, || {
                        storage::publish_standing(
                            directory,
                            &target.instance_dir(),
                            current.as_ref(),
                            &next,
                        )
                    })
                })?;
            }
            let preview = confirmation.is_none();
            Ok(json!({
                "state": if preview { "preview" } else { "applied" },
                "action": "grant",
                "standing": true,
                "instance": catalog.instance.instance_id,
                "device": member.device,
                "purposes": next.purposes,
                "fields": next.fields,
                "projections": preview.then_some(projections),
                "processor_route": processor,
                "model_route": catalog.model_route,
                "persona_revision": snapshot.revision,
                "revision": next.revision,
                "expires_at": null,
                "allow_canonical_readership": true,
                "confirmation": preview.then_some(token),
            }))
        })
        .map_err(|error| error.to_string())
}

/// End every future Persona disclosure of this device. The standing approval
/// is withdrawn first, so an interruption leaves only the one for a single purpose.
fn revoke_all(
    home: &Path,
    target: &Target,
    directory: &File,
    catalog: &PersonalUiaRecord,
    standing: &StandingPersona,
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let member = target.member();
    let timed = |confirmation: Option<&str>| {
        review(
            target,
            directory,
            catalog,
            home,
            PERSONA_DISCLOSURE_SLOT,
            None,
            confirmation,
        )
    };
    let live = matches!(
        storage::load_at(directory, &member.device, PERSONA_DISCLOSURE_SLOT),
        Ok(Some(row)) if !row.revoked
    );
    let timed_token = if live {
        timed(None)?.confirmation
    } else {
        None
    };
    let next = standing.revoke(next_standing_revision(Some(standing.revision))?);
    let token = standing_token(
        PERSONA_TOKEN,
        target,
        catalog,
        Some(standing),
        &next,
        &timed_token,
    )?;
    if let Some(confirmation) = confirmation {
        if confirmation != token {
            return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
        }
        storage::publish_standing(directory, &target.instance_dir(), Some(standing), &next)?;
        if let Some(timed_token) = timed_token.as_deref() {
            timed(Some(timed_token))?;
        }
    }
    let preview = confirmation.is_none();
    Ok(json!({
        "state": if preview { "preview" } else { "applied" },
        "action": "revoke",
        "standing": true,
        // In a preview, whether confirming also revokes a timed approval.
        "timed_revoked": timed_token.is_some(),
        "instance": catalog.instance.instance_id,
        "device": member.device,
        "revision": next.revision,
        "confirmation": preview.then_some(token),
    }))
}

/// Preview or confirm which current work every ordinary message sends to the
/// model until revoked. It covers the kinds shown here and none that appear later.
fn grant_context(
    home: &Path,
    target: &Target,
    fields: BTreeSet<ContextField>,
    confirmation: Option<&str>,
) -> Result<Value, String> {
    target
        .with_current_work_directory(|directory, catalog| {
            let member = target.member();
            if active_device(target.remote_dir(), member)?.tier != PermissionTier::Owner {
                return Err(HostError::Denied(
                    tr_for(
                        language(home),
                        "personal.context_owner",
                        "The working context approval needs an active owner device.",
                    )
                    .into(),
                ));
            }
            catalog.require_active()?;
            let (_, config) = installed_base(home, target, catalog)?;
            let processor = installed_processor(&config, catalog)?;
            let send = target.current_send_grant()?;
            let current = StandingContext::load(directory, &member.device)?;
            let next = StandingContext::grant(
                catalog,
                member,
                processor.clone(),
                fields,
                next_standing_revision(current.as_ref().map(|row| row.revision))?,
            )?;
            let token =
                standing_token(CONTEXT_TOKEN, target, catalog, current.as_ref(), &next, &())?;
            if let Some(confirmation) = confirmation {
                if confirmation != token {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                target.with_current_recall_grant(&send, || {
                    StandingContext::publish(
                        directory,
                        &target.instance_dir(),
                        current.as_ref(),
                        &next,
                    )
                })?;
            }
            let preview = confirmation.is_none();
            let language = language(home);
            let contents: BTreeMap<_, _> = next
                .fields()
                .iter()
                .map(|field| (*field, context_contents(language, *field)))
                .collect();
            Ok(json!({
                "state": if preview { "preview" } else { "applied" },
                "action": "grant",
                "context": true,
                "instance": catalog.instance.instance_id,
                "device": member.device,
                "fields": next.fields(),
                "contents": contents,
                "note": context_note(language),
                "processor_route": processor,
                "model_route": next.model(),
                "revision": next.revision,
                "expires_at": null,
                "allow_canonical_readership": true,
                "confirmation": preview.then_some(token),
            }))
        })
        .map_err(|error| error.to_string())
}

/// End the working context of this device. This works without a readable
/// configuration and for an assistant that is not active.
fn revoke_context(target: &Target, confirmation: Option<&str>) -> Result<Value, String> {
    target
        .with_current_work_directory(|directory, catalog| {
            let member = target.member();
            let current = StandingContext::load(directory, &member.device)?
                .filter(|row| !row.revoked)
                .ok_or(HostError::NotFound)?;
            let next = current.revoke(next_standing_revision(Some(current.revision))?);
            let token = standing_token(CONTEXT_TOKEN, target, catalog, Some(&current), &next, &())?;
            if let Some(confirmation) = confirmation {
                if confirmation != token {
                    return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
                }
                StandingContext::publish(directory, &target.instance_dir(), Some(&current), &next)?;
            }
            let preview = confirmation.is_none();
            Ok(json!({
                "state": if preview { "preview" } else { "applied" },
                "action": "revoke",
                "context": true,
                "instance": catalog.instance.instance_id,
                "device": member.device,
                "revision": next.revision,
                "confirmation": preview.then_some(token),
            }))
        })
        .map_err(|error| error.to_string())
}

fn show_context(home: &Path, target: &Target) -> Result<Value, String> {
    target
        .with_current_work_directory(|directory, catalog| {
            let member = target.member();
            let row = StandingContext::load(directory, &member.device)?;
            // Without a readable processor the approval is not used either.
            let current = |row: &StandingContext| {
                installed_base(home, target, catalog).is_ok_and(|(_, config)| {
                    installed_processor(&config, catalog).is_ok_and(|processor| {
                        row.binds_installed(catalog, member, &config, &processor)
                    })
                })
            };
            let state = match &row {
                None => "none",
                Some(row) if row.revoked => "revoked",
                Some(row) if !current(row) => "outdated",
                Some(row) if row.is_off() => "off",
                Some(_) => "on",
            };
            Ok(json!({
                "state": state,
                "context": true,
                "instance": catalog.instance.instance_id,
                "device": member.device,
                "fields": row.as_ref().map(StandingContext::fields),
                "model_route": row.as_ref().map(StandingContext::model),
                "revision": row.as_ref().map(|row| row.revision),
            }))
        })
        .map_err(|error| error.to_string())
}

/// Exactly what one approved kind sends.
fn context_contents(language: harw_config::UiLanguage, field: ContextField) -> &'static str {
    match field {
        ContextField::Goals => tr_for(
            language,
            "personal.context_contents_goals",
            "Text, status, priority, due date and first success criteria of the current goal, text and progress of its plan, and the open tasks.",
        ),
        ContextField::Agenda => tr_for(
            language,
            "personal.context_contents_agenda",
            "Kind and time of the next scheduled entries, and the text of reminders.",
        ),
        ContextField::Questions => tr_for(
            language,
            "personal.context_contents_questions",
            "Number, title, text and times of open questions and approvals.",
        ),
        ContextField::Work => tr_for(
            language,
            "personal.context_contents_work",
            "Kind, title, state, waiting reason, times and number of verified criteria of current and recently finished jobs.",
        ),
    }
}

fn context_note(language: harw_config::UiLanguage) -> &'static str {
    tr_for(
        language,
        "personal.context_note",
        "This is sent with every ordinary message from this device to the shown model until you revoke it. Each source still needs its own release. A Persona approval does not include this. A conversation excluded from memory sends nothing.",
    )
}

// Separate domains, so that no confirmation fits the other approval.
const PERSONA_TOKEN: &str = "harw.personal-uia.persona-standing/v1";
const CONTEXT_TOKEN: &str = "harw.personal-uia.context-standing/v1";

fn next_standing_revision(current: Option<NonZeroU64>) -> Result<NonZeroU64, HostError> {
    current
        .map_or(Some(NonZeroU64::MIN), |revision| revision.checked_add(1))
        .ok_or_else(|| HostError::Busy("Personal-UIA-Faktrevision ist ausgeschöpft.".into()))
}

/// Bind the exact transition and everything the owner reviewed with it.
fn standing_token<R: Serialize>(
    domain: &str,
    target: &Target,
    catalog: &PersonalUiaRecord,
    current: Option<&R>,
    next: &R,
    reviewed: &impl Serialize,
) -> Result<String, HostError> {
    let member = target.member();
    let payload = serde_json::to_vec(&(
        domain,
        target.profile_name(),
        target.directory_identity()?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        catalog,
        current,
        next,
        reviewed,
    ))
    .map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?;
    Ok(ContentDigest::of(&payload).to_string())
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
    let processor = installed_processor(&config, record)?;
    Ok((fields, processor, current))
}

fn installed_processor(
    config: &harw_config::ResolvedConfig,
    record: &PersonalUiaRecord,
) -> Result<String, HostError> {
    let route = record.model_route.as_ref().ok_or(HostError::NotFound)?;
    processor_route_for_config(
        config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct PersonaCommand {
        #[command(flatten)]
        args: PersonaArgs,
    }

    fn parse(tail: &[&str]) -> Result<PersonaAction, clap::Error> {
        let base = ["persona", "--device", "device-a", "--instance", "alice"];
        PersonaCommand::try_parse_from([base.as_slice(), tail].concat())
            .map(|parsed| parsed.args.action)
    }

    #[test]
    fn a_comparison_names_its_proposal() {
        assert!(matches!(
            parse(&["evaluate", "run", "--revision", "2"]),
            Ok(PersonaAction::Evaluate(_))
        ));
        assert!(parse(&["evaluate", "run"]).is_err());
        assert!(parse(&["evaluate"]).is_err());
    }

    #[test]
    fn export_import_and_the_remote_right_parse() {
        assert!(matches!(
            parse(&["export"]),
            Ok(PersonaAction::Export { output: None })
        ));
        assert!(matches!(
            parse(&["export", "--output", "persona.toml"]),
            Ok(PersonaAction::Export { output: Some(path) }) if path == Path::new("persona.toml")
        ));
        // A missing source parses and fails later with a readable message.
        assert!(matches!(
            parse(&["import"]),
            Ok(PersonaAction::Import {
                toml: None,
                identity: None,
                personality: None,
                user: None,
                allow_discover_readership: false,
                confirm: None,
            })
        ));
        assert!(parse(&["import", "--identity", "a", "--user", "b"]).is_ok());
        assert!(parse(&["import", "--toml", "a", "--identity", "b"]).is_err());
        assert!(matches!(
            parse(&["remote-edit", "--access", "off"]),
            Ok(PersonaAction::RemoteEdit {
                access: remote_editor::Access::Off,
                confirm: None,
            })
        ));
        assert!(parse(&["remote-edit"]).is_err());
        assert!(parse(&["remote-edit", "--access", "read"]).is_err());
    }

    #[test]
    fn an_import_names_exactly_one_kind_of_source_and_is_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        use personal_uia_persona::Import;
        let english = harw_config::UiLanguage::English;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("persona.toml");
        std::fs::write(&path, "[persona]\n")?;
        let file = Some(path.as_path());
        assert!(Import::read(english, None, [None; 3]).is_err());
        assert!(Import::read(english, file, [file, None, None]).is_err());
        assert!(matches!(
            Import::read(english, file, [None; 3])?,
            Import::Toml(text) if text == "[persona]\n"
        ));
        // The limit holds for all documents together.
        std::fs::write(&path, "a".repeat(20 * 1024))?;
        assert!(Import::read(english, None, [file, None, None]).is_ok());
        assert!(Import::read(english, None, [file, file, None]).is_err());
        std::fs::write(&path, [0xff])?;
        assert!(Import::read(english, file, [None; 3]).is_err());
        Ok(())
    }

    #[test]
    fn an_export_file_is_private_and_never_replaces_another()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("persona.toml");
        let value = json!({"toml": "[persona]\n", "omitted_learned": ["interests"]});
        let written = write_export(folder.path(), value.clone(), Some(&path))?;
        assert_eq!(written["output"], json!(path.display().to_string()));
        assert_eq!(std::fs::read_to_string(&path)?, "[persona]\n");
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(write_export(folder.path(), value.clone(), Some(&path)).is_err());
        assert_eq!(
            omitted_text(harw_config::UiLanguage::English, &value),
            ["Not exported because the value was learned here: interests"]
        );
        Ok(())
    }

    #[test]
    fn a_standing_grant_names_its_purposes_and_never_carries_a_deadline() {
        const DEADLINE: &str = "2026-12-13T23:59:00Z";
        let readership = "--allow-canonical-readership";
        assert!(matches!(
            parse(&["grant", "--expires-at", DEADLINE, readership]),
            Ok(PersonaAction::Grant {
                purpose: PreferenceScope::Converse,
                expires_at: Some(expires_at),
                until_revoked: false,
                purposes,
                include_lessons: false,
                include_notes,
                allow_canonical_readership: true,
                confirm: None,
            }) if expires_at == DEADLINE && purposes.is_empty() && include_notes.is_empty()
        ));
        // Without a date this is still a grant for one purpose, never the
        // standing approval.
        assert!(matches!(
            parse(&["grant", readership]),
            Ok(PersonaAction::Grant {
                purpose: PreferenceScope::Converse,
                expires_at: None,
                until_revoked: false,
                purposes,
                ..
            }) if purposes.is_empty()
        ));
        assert!(matches!(
            parse(&[
                "grant",
                "--until-revoked",
                "--purposes",
                "converse,explore-idea",
                readership,
            ]),
            Ok(PersonaAction::Grant { expires_at: None, until_revoked: true, purposes, .. })
                if purposes == [PreferenceScope::Converse, PreferenceScope::ExploreIdea]
        ));
        let standing = ["grant", "--until-revoked", "--purposes", "converse"];
        for rejected in [
            vec!["grant", "--until-revoked", readership],
            vec!["grant", "--expires-at", DEADLINE, "--purposes", "converse"],
            vec!["grant", "--until-revoked", "--purposes", "everything"],
            [standing.as_slice(), &["--expires-at", DEADLINE]].concat(),
            [standing.as_slice(), &["--purpose", "plan"]].concat(),
        ] {
            assert!(parse(&rejected).is_err());
        }
    }

    #[test]
    fn only_a_standing_grant_names_note_fields() {
        let notes = ["--include-notes", "strengths,own_travel"];
        let standing = ["grant", "--until-revoked", "--purposes", "converse"];
        for (more, lessons) in [(None, false), (Some("--include-lessons"), true)] {
            let tail: Vec<_> = standing.into_iter().chain(notes).chain(more).collect();
            assert!(matches!(
                parse(&tail),
                Ok(PersonaAction::Grant { until_revoked: true, include_lessons, include_notes, .. })
                    if include_lessons == lessons && include_notes == ["strengths", "own_travel"]
            ));
        }
        assert!(parse(&[["grant"].as_slice(), notes.as_slice()].concat()).is_err());
        assert!(parse(&[standing.as_slice(), &["--include-notes"]].concat()).is_err());
    }

    #[test]
    fn the_context_approval_names_its_kinds() {
        let readership = "--allow-canonical-readership";
        assert!(matches!(
            parse(&["context", "show"]),
            Ok(PersonaAction::Context {
                action: ContextAction::Show
            })
        ));
        assert!(matches!(
            parse(&["context", "grant", "--fields", "goals,work", readership]),
            Ok(PersonaAction::Context {
                action: ContextAction::Grant {
                    fields,
                    allow_canonical_readership: true,
                    confirm: None,
                },
            }) if fields == [ContextField::Goals, ContextField::Work]
        ));
        assert!(matches!(
            parse(&["context", "revoke", "--confirm", "code"]),
            Ok(PersonaAction::Context {
                action: ContextAction::Revoke { confirm: Some(code) },
            }) if code == "code"
        ));
        for rejected in [
            vec!["context"],
            vec!["context", "grant", readership],
            vec![
                "context",
                "grant",
                "--fields",
                "goals,everything",
                readership,
            ],
            vec!["context", "grant", "--fields", "", readership],
        ] {
            assert!(parse(&rejected).is_err());
        }
    }
}
