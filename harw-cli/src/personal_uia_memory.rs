//! Owner-reviewed personal memory. Legacy named disclosures and sealed
//! memory spaces have separate storage, selection and authority.

mod correction;
pub(crate) mod custody;
mod inspect;
mod persona;
mod reflection;
mod spaces;
mod storage;

use std::{
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    path::Path,
};

use clap::{Args, Subcommand};
use harw_memory::{FactStore, facts::redact};
use harw_runtime::personal_recall::{fact_text_projection_digest, processor_route_for_config};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::{GrantTerm, Target},
    personal_uia_provision::{INVALID_CONFIRMATION, STORAGE_ERROR},
    personal_uia_recall::ProcessorRoutePolicy,
};

pub(crate) use correction::matches_source;
#[cfg(test)]
pub(crate) use correction::{
    run_json as run_correction_json, seed_fixture as seed_correction_fixture,
};
pub(crate) use persona::installed_profile_base;
#[cfg(test)]
pub(crate) use persona::run_json as run_persona_json;
pub(crate) use persona::{
    PersonaArgs, installed_base as installed_persona_base, run as run_persona,
};
#[cfg(feature = "onion-internal-probe")]
pub(crate) use spaces::MemorySource;
pub(crate) use spaces::ending;
pub(crate) use spaces::local_conversations;
pub(crate) use spaces::{Finding, Kept, RememberDirective, keep_finding};
#[cfg(test)]
pub(crate) use spaces::{LessonCopy, LessonDestination};
pub(crate) use spaces::{
    MAX_WORK_RECORD_BYTES, WorkAuthority, review_work_records, with_background_records,
    work_records_stand,
};
pub(crate) use spaces::{
    OutreachFact, SpaceSelection, outreach_fact_stands, outreach_offers, with_outreach_fact,
};
pub(crate) use spaces::{SetupMemory, setup_memory};
pub(crate) use spaces::{SetupSpace, setup_space};
pub(crate) use spaces::{
    SharedAuthor, SharedChange, SharedLessons, SharedRecord, SharedWithdrawal,
    shared_lesson_receipt, shared_lessons, shared_withdraw, shared_write,
};
pub(crate) use spaces::{
    WholeMemory, check_whole_memory, export_whole_memory, restore_whole_memory, whole_memory,
};
pub(crate) use spaces::{fact_shown, install_memory, promote_note_for};
#[cfg(test)]
pub(crate) use storage::open_fact_store;
#[cfg(test)]
pub(crate) use storage::publish_test_standing;
pub(crate) use storage::{
    MemoryRecord, RecallDirectory, StandingPersona, definition_disclosures, standing,
    withdraw_standing,
};

// A private selector in its own digest domain. It is not a valid fact name.
pub(crate) const PERSONA_DISCLOSURE_SLOT: &str = "persona/definition";
// The standing approval for ordinary messages. Also not a valid fact name, and
// no memory row can use it.
pub(crate) const PERSONA_STANDING_SLOT: &str = "persona/standing";
// The approval to send setup checks with a setup question. Not a valid fact
// name either, so neither a fact nor a Persona approval can stand in for it.
pub(crate) const SETUP_DISCLOSURE_SLOT: &str = "setup/checks";

const MAX_STDIN_BYTES: usize = 3 * 1024;
const MAX_TTL: SignedDuration = SignedDuration::from_secs(24 * 60 * 60);
const FACT_DESCRIPTION: &str = "Owner-approved Personal UIA fact";
const SETUP_DISCLOSURE_NOTE: &str = "With every /setup question from this device, these check results are sent to the shown model until you revoke it. They name the memories in use, but contain no paths, addresses, keys, logs or facts. Answers can repeat them to all authorized readers of this conversation.";
const EXPIRY_REQUIRED: &str = "Ohne Ablaufzeitpunkt erfordert die Freigabe ein aktives Owner-Gerät. Gib für andere Geräte --expires-at an.";

#[derive(Args, Debug)]
pub struct MemoryArgs {
    /// Bestehende Geräte-ID des Eigentümers.
    #[arg(long)]
    device: String,
    /// Exakte Instanz-ID, falls das Profil mehrere Personal UIAs hat.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    action: MemoryAction,
}

#[derive(Subcommand, Debug)]
enum MemoryAction {
    /// Getrennte, verschlüsselte Speicher und deren Zugriffsrechte verwalten.
    Spaces(spaces::SpaceArgs),
    /// Zeigt Freigabe und lokale Dateispuren eines einzelnen Fakts ohne seinen Inhalt.
    Inspect {
        #[arg(long)]
        fact: String,
    },
    /// Einen benannten Fakt aus stdin zur ausdrücklichen Offenlegung freigeben.
    Grant(GrantArgs),
    /// Den verifizierten Bericht eines abgeschlossenen Intent Cycle freigeben.
    /// Liest kein stdin.
    #[command(verbatim_doc_comment)]
    GrantResult {
        /// Exakte Trigger-ID des zugelassenen Auftrags.
        #[arg(long)]
        trigger: String,
        /// Erlaubt eine gesondert bestätigte, lokale Reflexion der geprüften Kennzahlen.
        #[arg(long)]
        allow_reflection: bool,
        /// Exakte Work-ID mit abgeschlossenem, überprüfbarem Versuch.
        #[arg(long)]
        work: String,
        #[command(flatten)]
        grant: GrantArgs,
    },
    /// Die Abschlussbestätigung eines persönlichen WorkDriver-Auftrags freigeben. Liest kein stdin.
    GrantWorkResult {
        /// Exakte Work-ID aus dem freigegebenen Arbeitsbereich.
        #[arg(long)]
        work: String,
        #[command(flatten)]
        grant: GrantArgs,
    },
    /// Einen ausdrücklich zugelassenen Cycle-Bericht lokal auswerten.
    ReflectResult(reflection::ReviewArgs),
    /// Einen gespeicherten /correct-Beitrag prüfen. Liest den ursprünglichen Beitrag aus stdin.
    Correct(ObservationArgs),
    /// /fact-feedback für die angegebene Faktrevision lokal prüfen. Liest den Originalbeitrag aus stdin.
    Feedback(ObservationArgs),
    /// Freigabe künftiger Modellaufrufe für diesen exakten Fakt widerrufen.
    Revoke {
        #[arg(long)]
        fact: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Widerruft die Offenlegung und entfernt lokale Kopien dieses exakten Fakts.
    Forget {
        #[arg(long)]
        fact: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Erlaubt, dass jede /setup-Frage dieses Geräts die lokalen Prüfergebnisse
    /// an das angezeigte Modell sendet. Liest kein stdin.
    #[command(verbatim_doc_comment)]
    SetupDisclosure(SetupDisclosureArgs),
}

#[derive(Args, Debug)]
struct SetupDisclosureArgs {
    /// Absoluter RFC-3339-Ablauf. Ohne Angabe gilt die Freigabe eines Owner-Geräts bis zum Ende
    /// der Gerätefreigabe. Andere Geräte brauchen einen Zeitpunkt innerhalb von 24 Stunden.
    #[arg(long, conflicts_with = "revoke")]
    expires_at: Option<String>,
    /// Die Prüfergebnisse dürfen dem Modell mitgeteilt und in Antworten des kanonischen Gesprächs sichtbar werden.
    #[arg(long, conflicts_with = "revoke")]
    allow_canonical_readership: bool,
    /// Widerruft die Freigabe für künftige Fragen.
    #[arg(long)]
    revoke: bool,
    /// Bestätigungscode aus der Vorschau.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Args, Debug)]
struct ObservationArgs {
    #[arg(long)]
    source: std::path::PathBuf,
    #[arg(long)]
    allow_canonical_readership: bool,
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Args, Debug)]
struct GrantArgs {
    #[arg(long)]
    fact: String,
    /// Absoluter RFC-3339-Ablauf. Ohne Angabe gilt die Freigabe eines Owner-Geräts bis zum Ende
    /// der Gerätefreigabe. Andere Geräte brauchen einen Zeitpunkt innerhalb von 24 Stunden.
    #[arg(long)]
    expires_at: Option<String>,
    /// Der Fakt darf dem Modell mitgeteilt und in Antworten des kanonischen Gesprächs sichtbar werden.
    #[arg(long)]
    allow_canonical_readership: bool,
    /// Erzeugt nach Bestätigung einen Code für künftig prüfbare Korrekturen dieses Fakts.
    #[arg(long)]
    allow_corrections: bool,
    /// Bestätigungscode aus der Vorschau. Bei grant erneut identisches stdin liefern.
    #[arg(long)]
    confirm: Option<String>,
}

impl GrantArgs {
    fn expiry(&self) -> Result<Option<Timestamp>, String> {
        requested_expiry(self.allow_canonical_readership, self.expires_at.as_deref())
    }
}

/// `None` without a date. Every grant first names its readers.
fn requested_expiry(
    allow_canonical_readership: bool,
    expires_at: Option<&str>,
) -> Result<Option<Timestamp>, String> {
    if !allow_canonical_readership {
        return Err(
            "Bestätige die Leserschaft des kanonischen Gesprächs mit --allow-canonical-readership."
                .into(),
        );
    }
    expires_at
        .map(str::parse::<Timestamp>)
        .transpose()
        .map_err(|_| "Gib einen absoluten RFC-3339-Ablaufzeitpunkt mit Zeitzone an.".into())
}

impl SetupDisclosureArgs {
    /// The requested end of a grant, or `None` for a revocation.
    fn change(&self) -> Result<Option<Option<Timestamp>>, String> {
        if self.revoke {
            return Ok(None);
        }
        requested_expiry(self.allow_canonical_readership, self.expires_at.as_deref()).map(Some)
    }
}

// Keep the existing cycle preview and its confirmation bytes stable.
#[derive(Clone, Serialize)]
#[serde(untagged)]
enum ResultSource {
    Cycle {
        trigger: WorkId,
        work: WorkId,
        #[serde(skip_serializing_if = "Option::is_none")]
        reflection_epoch: Option<NonZeroU64>,
    },
    WorkDriver {
        work: WorkId,
        coordinator_epoch: NonZeroU64,
    },
}

impl ResultSource {
    fn action(&self) -> &'static str {
        match self {
            Self::Cycle { .. } => "grant-result",
            Self::WorkDriver { .. } => "grant-work-result",
        }
    }

    fn reference(&self) -> String {
        match self {
            Self::Cycle { trigger, work, .. } => format!(
                "\nErgebnis aus Trigger {} / Auftrag {}",
                trigger.as_str().escape_default(),
                work.as_str().escape_default(),
            ),
            Self::WorkDriver {
                work,
                coordinator_epoch,
            } => format!(
                "\nWorkDriver-Auftrag {} · Koordinator-Epoche {coordinator_epoch}",
                work.as_str().escape_default(),
            ),
        }
    }
}

fn reviewed_result(grant: &GrantArgs, work: &str) -> Result<(WorkId, Option<Timestamp>), String> {
    if grant.allow_corrections {
        return Err("Gesprächskorrekturen können nur für einen manuell freigegebenen Fakt aktiviert werden.".into());
    }
    let id = WorkId::try_from_str(work).map_err(|_| "Ungültige Work-ID.")?;
    Ok((id, grant.expiry()?))
}

struct GrantInput {
    body: Option<Zeroizing<String>>,
    processor_route: Option<String>,
    digest: ContentDigest,
    /// `None` asks for the exact expiry of the current send grant.
    expires_at: Option<Timestamp>,
    result_source: Option<ResultSource>,
    allow_corrections: bool,
}

impl GrantInput {
    fn new(
        body: Zeroizing<String>,
        expires_at: Option<Timestamp>,
        result_source: Option<ResultSource>,
    ) -> Result<Self, HostError> {
        let digest = fact_text_projection_digest(FACT_DESCRIPTION, &body)
            .map_err(|_| HostError::Protocol("Der Personal-UIA-Fakt ist zu groß.".into()))?;
        Ok(Self {
            body: Some(body),
            processor_route: None,
            digest,
            expires_at,
            result_source,
            allow_corrections: false,
        })
    }
}

struct GrantDetails {
    fact_name: String,
    fact_digest: ContentDigest,
    processor_route: String,
    expires_at: Timestamp,
}

pub(crate) fn valid_fact_name(name: &str) -> bool {
    FactStore::is_valid_name(name)
}

#[cfg(test)]
pub(crate) fn publish_fixture(
    instance_dir: &Path,
    catalog: &PersonalUiaRecord,
    member: &harw_session_host::membership::VerifiedUserMembership,
    send: &harw_session_host::uia_grants::PersonalUiaGrantState,
    fact_name: &str,
    body: &str,
    processor_route: &str,
) -> Result<MemoryRecord, HostError> {
    let instance = crate::personal_uia_provision::open_private(instance_dir)?;
    let body = read_fact_body(body.as_bytes()).map_err(HostError::Protocol)?;
    let fact_digest = fact_text_projection_digest(FACT_DESCRIPTION, &body)
        .map_err(|_| HostError::Protocol("invalid memory fixture".into()))?;
    let record = MemoryRecord::grant(
        catalog,
        member,
        send,
        GrantDetails {
            fact_name: fact_name.to_owned(),
            fact_digest,
            processor_route: processor_route.to_owned(),
            expires_at: send.expires_at,
        },
        NonZeroU64::MIN,
    )?;
    storage::publish(&instance, instance_dir, None, &record, Some(body.as_str()))?;
    Ok(record)
}

#[derive(Serialize)]
#[serde(untagged)]
enum CommandReport {
    Spaces(serde_json::Value),
    Change(Box<Report>),
    Inspection(inspect::Inspection),
    Reflection(Box<reflection::Report>),
}

pub(crate) fn run(global: &GlobalArgs, args: MemoryArgs) -> Result<(), String> {
    let Some(report) = run_report(global, args, std::env::current_dir, || {
        read_fact_body(io::stdin().lock())
    })?
    else {
        return Ok(());
    };
    let json = serde_json::to_value(&report).map_err(|_| STORAGE_ERROR)?;
    let text = match report {
        CommandReport::Spaces(report) => {
            serde_json::to_string_pretty(&report).map_err(|_| STORAGE_ERROR)?
        }
        CommandReport::Change(report) => report.text(),
        CommandReport::Inspection(report) => report.text(),
        CommandReport::Reflection(report) => report.text(),
    };
    Printer::new(global.output()).value(&text, json)
}

#[cfg(test)]
pub(crate) fn memory_command_fixture(
    global: &GlobalArgs,
    args: MemoryArgs,
    workspace: &Path,
    input: &[u8],
) -> Result<serde_json::Value, String> {
    if matches!(
        &args.action,
        MemoryAction::Correct(_) | MemoryAction::Feedback(_)
    ) {
        return correction::review_json(
            global,
            &args.device,
            args.instance.as_deref(),
            &args.action,
            input,
        );
    }
    let report = run_report(
        global,
        args,
        || Ok(workspace.to_owned()),
        || read_fact_body(input),
    )?
    .ok_or("missing memory report")?;
    serde_json::to_value(report).map_err(|_| STORAGE_ERROR.into())
}

// Only the work-result command needs the approved local workspace. Resolve
// it lazily so other memory commands remain independent of the current path.
fn run_report(
    global: &GlobalArgs,
    args: MemoryArgs,
    current_dir: impl FnOnce() -> io::Result<std::path::PathBuf>,
    read_grant: impl FnOnce() -> Result<Zeroizing<String>, String>,
) -> Result<Option<CommandReport>, String> {
    let (fact_name, confirmation) = match &args.action {
        MemoryAction::Spaces(spaces) => {
            return spaces::run(
                global,
                &args.device,
                args.instance.as_deref(),
                spaces,
                read_grant,
            )
            .map(|report| Some(CommandReport::Spaces(report)));
        }
        MemoryAction::Inspect { fact } => (fact.as_str(), None),
        MemoryAction::ReflectResult(review) => (&review.fact[..], review.confirm.as_deref()),
        MemoryAction::Grant(grant)
        | MemoryAction::GrantResult { grant, .. }
        | MemoryAction::GrantWorkResult { grant, .. } => {
            (grant.fact.as_str(), grant.confirm.as_deref())
        }
        MemoryAction::Correct(_) | MemoryAction::Feedback(_) => {
            return correction::run(global, &args.device, args.instance.as_deref(), &args.action)
                .map(|()| None);
        }
        MemoryAction::Revoke { fact, confirm } | MemoryAction::Forget { fact, confirm } => {
            (fact.as_str(), confirm.as_deref())
        }
        // Its slot is no fact name.
        MemoryAction::SetupDisclosure(request) => {
            return setup_disclosure(global, &args.device, args.instance.as_deref(), request)
                .map(|report| Some(CommandReport::Spaces(report)));
        }
    };
    if !valid_fact_name(fact_name) {
        return Err("Gib einen Faktnamen aus Kleinbuchstaben, Zahlen und Bindestrichen an.".into());
    }
    check_confirmation(confirmation)?;
    // Never hold the owner, epoch or memory locks while waiting for stdin.
    let (stdin_grant, candidate) = match &args.action {
        MemoryAction::Grant(grant) => {
            let expires_at = grant.expiry()?;
            let mut input = GrantInput::new(read_grant()?, expires_at, None)
                .map_err(|error| error.to_string())?;
            input.allow_corrections = grant.allow_corrections;
            (Some(input), None)
        }
        MemoryAction::ReflectResult(review) if review.candidate_stdin => {
            (None, Some(read_grant()?))
        }
        _ => (None, None),
    };
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(args.device.as_str())
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, args.instance.as_deref()))?;
    let apply = |directory: &File, catalog: &PersonalUiaRecord, grant: Option<&GrantInput>| {
        review(
            &target,
            directory,
            catalog,
            &home,
            fact_name,
            grant,
            confirmation,
        )
    };
    let report = match &args.action {
        MemoryAction::Inspect { fact } => {
            let inspection =
                inspect::read(&home, &target, fact).map_err(|error| error.to_string())?;
            return Ok(Some(CommandReport::Inspection(inspection)));
        }
        MemoryAction::GrantWorkResult { work, grant } => {
            let (work, expires_at) = reviewed_result(grant, work)?;
            // A preview cannot authorize a different gateway incarnation.
            target.with_current_work_directory_at_live_epoch(|directory, _, catalog, epoch| {
                let cwd = current_dir().map_err(|_| HostError::NotFound)?;
                let body = crate::personal_uia_capabilities::activity::fact_body(
                    &home, &cwd, &target, directory, catalog, &work, epoch,
                )?;
                let source = ResultSource::WorkDriver {
                    work,
                    coordinator_epoch: epoch,
                };
                let input = GrantInput::new(checked_result_body(body)?, expires_at, Some(source))?;
                apply(directory, catalog, Some(&input))
            })
        }
        MemoryAction::GrantResult {
            trigger,
            work,
            grant,
            allow_reflection,
        } => {
            let trigger =
                WorkId::try_from_str(trigger.as_str()).map_err(|_| "Ungültige Trigger-ID.")?;
            let (work, expires_at) = reviewed_result(grant, work)?;
            let submit = |directory: &File, catalog: &PersonalUiaRecord, reflection_epoch| {
                let body = crate::personal_uia_result::fact_body(&home, &target, &trigger, &work)?;
                let source = ResultSource::Cycle {
                    trigger,
                    work,
                    reflection_epoch,
                };
                let input = GrantInput::new(checked_result_body(body)?, expires_at, Some(source))?;
                apply(directory, catalog, Some(&input))
            };
            if *allow_reflection {
                target.with_current_work_directory_at_live_epoch(|directory, _, catalog, epoch| {
                    submit(directory, catalog, Some(epoch))
                })
            } else {
                target.with_current_work_directory(|directory, catalog| {
                    submit(directory, catalog, None)
                })
            }
        }
        MemoryAction::ReflectResult(review) => {
            let report = reflection::review(
                &home,
                &target,
                review,
                candidate.as_ref().map(|value| value.as_str()),
            )
            .map_err(|error| error.to_string())?;
            return Ok(Some(CommandReport::Reflection(Box::new(report))));
        }
        MemoryAction::Forget { .. } => target.with_current_work_directory(|directory, catalog| {
            review_forget(&target, directory, catalog, fact_name, confirmation)
        }),
        MemoryAction::Grant(_) | MemoryAction::Revoke { .. } => {
            target.with_current_work_directory(|directory, catalog| {
                apply(directory, catalog, stdin_grant.as_ref())
            })
        }
        MemoryAction::Correct(_)
        | MemoryAction::Feedback(_)
        | MemoryAction::Spaces(_)
        | MemoryAction::SetupDisclosure(_) => {
            return Err(INVALID_CONFIRMATION.into());
        }
    }
    .map_err(|error| error.to_string())?;
    Ok(Some(CommandReport::Change(Box::new(report))))
}

/// The form of a confirmation code. Whether it is the right one is decided
/// later with the current record.
fn check_confirmation(confirmation: Option<&str>) -> Result<(), String> {
    if confirmation.is_some_and(|token| {
        token.len() != 64
            || !token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(INVALID_CONFIRMATION.into());
    }
    Ok(())
}

/// Preview, grant or revoke the approval for the setup checks of one device.
/// It covers fixed categories and no particular result, so it stays valid when
/// a check changes.
fn setup_disclosure(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    request: &SetupDisclosureArgs,
) -> Result<serde_json::Value, String> {
    let change = request.change()?;
    let confirmation = request.confirm.as_deref();
    check_confirmation(confirmation)?;
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    target
        .with_current_work_directory(|directory, catalog| {
            let grant = match change {
                Some(expires_at) => Some(GrantInput {
                    body: None,
                    processor_route: Some(current_processor(&home, &target, catalog)?),
                    digest: crate::personal_uia_setup::disclosure_digest(),
                    expires_at,
                    result_source: None,
                    allow_corrections: false,
                }),
                None => None,
            };
            let report = review(
                &target,
                directory,
                catalog,
                &home,
                SETUP_DISCLOSURE_SLOT,
                grant.as_ref(),
                confirmation,
            )?;
            let row = serde_json::json!({
                "state": report.state,
                "action": report.action,
                "instance": report.instance,
                "device": report.device,
                "processor_route": grant.as_ref().and_then(|grant| grant.processor_route.as_deref()),
                "disclosure_digest": report.fact_digest,
                "revision": report.revision,
                "allow_canonical_readership": report.allow_canonical_readership,
                "model_route": report.model_route,
                "contents": crate::personal_uia_setup::CATEGORIES,
                // Neither is true of a revocation.
                "note": grant.is_some().then(|| harw_tui::i18n::tr_for(
                    crate::onboarding::setup_language(&home)
                        .unwrap_or(harw_config::UiLanguage::English),
                    "personal.setup_disclosure_note",
                    SETUP_DISCLOSURE_NOTE,
                )),
                "request": grant.is_some().then_some("/setup <Frage>"),
                "confirmation": report.confirmation,
            });
            Ok(with_term(row, report.term.0))
        })
        .map_err(|error| error.to_string())
}

fn review(
    target: &Target,
    directory: &File,
    catalog: &PersonalUiaRecord,
    home: &Path,
    fact_name: &str,
    grant: Option<&GrantInput>,
    confirmation: Option<&str>,
) -> Result<Report, HostError> {
    let allow_corrections = grant.is_some_and(|request| request.allow_corrections);
    let member = target.member();
    let current = storage::load_at(directory, &member.device, fact_name)?;
    let result_source = grant.and_then(|request| request.result_source.as_ref());
    let followed_result = result_source.is_some() && catalog.profile_policy.is_some();
    let revision = match &current {
        Some(previous) => previous
            .revision
            .checked_add(1)
            .ok_or_else(|| HostError::Busy("Personal-UIA-Faktrevision ist ausgeschöpft.".into()))?,
        None => NonZeroU64::MIN,
    };
    let (mut next, send_grant) = if let Some(grant) = grant {
        let send = target.current_send_grant()?;
        let expires_at = approved_expiry(target, grant.expires_at, send.expires_at)?;
        let processor_route = if followed_result {
            followed_processor(home, target, catalog)?
        } else if let Some(processor) = &grant.processor_route {
            processor.clone()
        } else {
            current_processor(home, target, catalog)?
        };
        let next = MemoryRecord::grant(
            catalog,
            member,
            &send,
            GrantDetails {
                fact_name: fact_name.to_owned(),
                fact_digest: grant.digest,
                processor_route,
                expires_at,
            },
            revision,
        )?;
        (next, Some(send))
    } else {
        let next = current
            .as_ref()
            .filter(|previous| !previous.revoked)
            .ok_or(HostError::NotFound)?
            .revoke(revision);
        (next, None)
    };
    if let Some(ResultSource::Cycle {
        trigger,
        work,
        reflection_epoch: Some(_),
    }) = result_source
    {
        let source = reflection::source(&next, trigger, work)?;
        next.enable_reflection(source)?;
    }
    let effect = result_source.map_or(
        ConfirmationEffect::Disclosure,
        ConfirmationEffect::GrantResult,
    );
    let token = confirmation_token(
        target,
        catalog,
        current.as_ref(),
        &next,
        effect,
        allow_corrections,
    )?;
    let mut correction_code = None;
    let preview = match confirmation {
        None => true,
        Some(value) if value == token => {
            if allow_corrections {
                let code = correction::CorrectionCode::generate()?;
                next.enable_corrections(code.clone())?;
                correction_code = Some(code);
            }
            let publish = || {
                storage::publish(
                    directory,
                    &target.instance_dir(),
                    current.as_ref(),
                    &next,
                    grant.and_then(|request| request.body.as_ref().map(|body| body.as_str())),
                )
            };
            if let Some(send) = &send_grant {
                target.with_current_recall_grant(send, || {
                    // Profile files can change while the grant lock is acquired.
                    // Check the exact processor that the owner just reviewed.
                    if followed_result {
                        let processor = followed_processor(home, target, catalog)?;
                        if !next.permits(
                            catalog,
                            member,
                            send.revision,
                            send.expires_at,
                            &processor,
                            Timestamp::now(),
                        ) {
                            return Err(HostError::Revoked);
                        }
                    }
                    publish()
                })?;
            } else {
                publish()?;
            }
            false
        }
        Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    };
    Ok(Report {
        version: 1,
        state: if preview { "preview" } else { "applied" },
        action: if next.revoked {
            "revoke"
        } else {
            result_source.map_or("grant", ResultSource::action)
        },
        instance: catalog.instance.instance_id.as_str().to_owned(),
        canonical_session: catalog.canonical_session.to_string(),
        device: member.device.as_str().to_owned(),
        fact: fact_name.to_owned(),
        fact_digest: next.fact_digest,
        revision,
        term: ApprovalTerm((!next.revoked).then_some(next.expires_at)),
        allow_canonical_readership: !next.revoked,
        model_route: catalog.model_route.clone(),
        result_source: result_source.cloned(),
        result_preview: grant
            .filter(|request| preview && request.result_source.is_some())
            .and_then(|request| request.body.as_ref().map(|body| body.as_str().to_owned())),
        confirmation: preview.then_some(token),
        correction_code,
        allow_corrections,
    })
}

fn review_forget(
    target: &Target,
    directory: &File,
    catalog: &PersonalUiaRecord,
    fact_name: &str,
    confirmation: Option<&str>,
) -> Result<Report, HostError> {
    let member = target.member();
    let mounted = RecallDirectory::new(
        target.instance_dir(),
        std::sync::Arc::new(directory.try_clone()?),
    );
    let (current, clean) =
        mounted.with_locked_disclosure(&member.device, fact_name, |root, row| {
            if !row.belongs_to_fact_namespace(catalog, member) {
                return Err(HostError::NotFound);
            }
            let clean = row.revoked && matches!(storage::has_fact_artifacts(root, &row), Ok(false));
            Ok((row, clean))
        })?;
    // A lost completion acknowledgment may prompt another review. Only an
    // already revoked, empty slot can reuse the existing tombstone.
    let next =
        if clean {
            current.clone()
        } else {
            current.revoke(current.revision.checked_add(1).ok_or_else(|| {
                HostError::Busy("Personal-UIA-Faktrevision ist ausgeschöpft.".into())
            })?)
        };
    let token = confirmation_token(
        target,
        catalog,
        Some(&current),
        &next,
        ConfirmationEffect::Forget,
        false,
    )?;
    if let Some(confirmation) = confirmation {
        if token != confirmation {
            return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
        }
        storage::forget(directory, &target.instance_dir(), &current, &next)?;
    }
    Ok(Report {
        version: 1,
        state: if confirmation.is_none() {
            "preview"
        } else {
            "applied"
        },
        action: "forget",
        instance: catalog.instance.instance_id.as_str().to_owned(),
        canonical_session: catalog.canonical_session.to_string(),
        device: member.device.as_str().to_owned(),
        fact: fact_name.to_owned(),
        fact_digest: current.fact_digest,
        revision: next.revision,
        term: ApprovalTerm(None),
        allow_canonical_readership: false,
        model_route: None,
        result_source: None,
        result_preview: None,
        confirmation: confirmation.is_none().then_some(token),
        correction_code: None,
        allow_corrections: false,
    })
}

enum ConfirmationEffect<'a> {
    Disclosure,
    GrantResult(&'a ResultSource),
    Forget,
    Correction,
    Feedback,
    Reflection(NonZeroU64),
}

fn confirmation_token(
    target: &Target,
    catalog: &PersonalUiaRecord,
    current: Option<&MemoryRecord>,
    next: &MemoryRecord,
    effect: ConfirmationEffect<'_>,
    allow_corrections: bool,
) -> Result<String, HostError> {
    let member = target.member();
    let exact = (
        "harw.personal-uia.memory-disclosure/v1",
        target.profile_name(),
        target.directory_identity()?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        catalog,
        current,
        next,
    );
    let payload = match effect {
        ConfirmationEffect::Disclosure => serde_json::to_vec(&exact),
        ConfirmationEffect::GrantResult(source) => {
            let domain = match source {
                ResultSource::Cycle { .. } => "harw.personal-uia.memory-grant-result/v1",
                ResultSource::WorkDriver { .. } => "harw.personal-uia.memory-grant-work-result/v1",
            };
            serde_json::to_vec(&(domain, exact, source))
        }
        ConfirmationEffect::Forget => {
            serde_json::to_vec(&("harw.personal-uia.memory-forget/v1", exact))
        }
        ConfirmationEffect::Correction => {
            serde_json::to_vec(&("harw.personal-uia.memory-correct/v1", exact))
        }
        ConfirmationEffect::Reflection(epoch) => {
            serde_json::to_vec(&("harw.personal-uia.memory-reflect-result/v1", epoch, exact))
        }
        ConfirmationEffect::Feedback => {
            serde_json::to_vec(&("harw.personal-uia.memory-feedback/v1", exact))
        }
    }
    .map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?;
    let digest = ContentDigest::of(&payload);
    if allow_corrections {
        let bytes = serde_json::to_vec(&("harw.personal-uia.memory-enable-corrections/v1", digest))
            .map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?;
        return Ok(ContentDigest::of(&bytes).to_string());
    }
    Ok(digest.to_string())
}

// Feedback, corrections and their inspection must agree with the live
// conversation even while the catalog still names an installed former model.
fn observation_processor(
    home: &Path,
    target: &Target,
    catalog: &PersonalUiaRecord,
) -> Result<String, HostError> {
    if catalog.profile_policy.is_some() {
        followed_processor(home, target, catalog)
    } else {
        current_processor(home, target, catalog)
    }
}

// A successful job and a still-installed old model do not imply that the
// profile signer, gateway selection or runtime configuration are current.
fn followed_processor(
    home: &Path,
    target: &Target,
    catalog: &PersonalUiaRecord,
) -> Result<String, HostError> {
    let policy = catalog.profile_policy.as_ref().ok_or(HostError::Revoked)?;
    let route = catalog.model_route.as_ref().ok_or(HostError::Revoked)?;
    let (_, destination) =
        crate::personal_uia_cycle::execution::approved_config(home, target, route)?;
    let profile =
        harw_home::profile_dir(home, target.profile_name()).map_err(|_| HostError::Revoked)?;
    let runtime = ProcessorRoutePolicy::new(home, &profile)?.load()?;
    let selected = crate::personal_uia_model::followed_selection(&runtime, policy)
        .map_err(|_| HostError::Revoked)?;
    if &selected.route != route || selected.destination != destination {
        return Err(HostError::Revoked);
    }
    processor_route_for_config(
        &runtime,
        &route.provider,
        &route.model,
        catalog.config_revision,
    )
    .map_err(|_| HostError::Revoked)
}

fn current_processor(
    home: &std::path::Path,
    target: &Target,
    catalog: &PersonalUiaRecord,
) -> Result<String, HostError> {
    let route = catalog.model_route.as_ref().ok_or_else(|| {
        HostError::Denied("Die Personal-UIA-Modellroute ist noch nicht bestätigt.".into())
    })?;
    let profile = harw_home::profile_dir(home, target.profile_name())
        .map_err(|_| HostError::Storage(STORAGE_ERROR.into()))?;
    let config = ProcessorRoutePolicy::new(home, &profile)?.load()?;
    processor_route_for_config(
        &config,
        &route.provider,
        &route.model,
        catalog.config_revision,
    )
    .map_err(|_| {
        HostError::Denied("Die bestätigte Personal-UIA-Modellroute ist nicht verfügbar.".into())
    })
}

fn check_expiry(
    now: Timestamp,
    requested: Timestamp,
    current_send: Timestamp,
) -> Result<(), HostError> {
    if requested <= now || requested > current_send || requested.duration_since(now) > MAX_TTL {
        return Err(HostError::Denied(
            "Die Faktfreigabe muss in der Zukunft, innerhalb von 24 Stunden und spätestens mit der Sendefreigabe ablaufen.".into(),
        ));
    }
    Ok(())
}

/// An Owner device may keep an approval for as long as its own send grant.
fn check_owner_expiry(
    now: Timestamp,
    requested: Timestamp,
    current_send: Timestamp,
) -> Result<(), HostError> {
    if requested <= now || requested > current_send {
        return Err(HostError::Denied(
            "Die Freigabe muss in der Zukunft und spätestens mit der Sendefreigabe ablaufen."
                .into(),
        ));
    }
    Ok(())
}

/// Runs under the policy guard. Without a date the approval ends exactly with
/// the send grant, so preview and confirmation stay equal.
fn approved_expiry(
    target: &Target,
    requested: Option<Timestamp>,
    send: Timestamp,
) -> Result<Timestamp, HostError> {
    // An unreadable device registry means the stricter rule.
    let owner = crate::personal_uia_grant::active_device(target.remote_dir(), target.member())
        .is_ok_and(|device| device.tier == harw_types::PermissionTier::Owner);
    resolve_expiry(owner, Timestamp::now(), requested, send)
}

fn resolve_expiry(
    owner: bool,
    now: Timestamp,
    requested: Option<Timestamp>,
    send: Timestamp,
) -> Result<Timestamp, HostError> {
    if requested.is_none() && !owner {
        return Err(HostError::Denied(EXPIRY_REQUIRED.into()));
    }
    let expiry = requested.unwrap_or(send);
    if owner {
        check_owner_expiry(now, expiry, send)?;
    } else {
        check_expiry(now, expiry, send)?;
    }
    Ok(expiry)
}

/// The stored expiry of an approval, or `None` without one. Only its display
/// follows the device grant and names an endless approval as such.
#[derive(Clone, Copy)]
struct ApprovalTerm(Option<Timestamp>);

impl ApprovalTerm {
    fn text(self) -> String {
        match self.0 {
            Some(time) if time == harw_session_host::uia_grants::UNTIL_REVOKED => {
                "\nGültig bis zum Widerruf. Die Freigabe endet auch, wenn die Gerätefreigabe widerrufen oder ersetzt wird, und wirkt nur, solange das Gerät ein Owner-Gerät ist.".to_owned()
            }
            Some(time) => format!("\nAblauf: {time}"),
            None => String::new(),
        }
    }
}

impl Serialize for ApprovalTerm {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        GrantTerm::new(self.0).serialize(serializer)
    }
}

/// Add the displayed term of an approval to a reported row.
pub(crate) fn with_term(
    mut row: serde_json::Value,
    expires_at: Option<Timestamp>,
) -> serde_json::Value {
    let term = serde_json::json!(ApprovalTerm(expires_at));
    if let (Some(row), serde_json::Value::Object(term)) = (row.as_object_mut(), term) {
        row.extend(term);
    }
    row
}

fn read_fact_body(input: impl Read) -> Result<Zeroizing<String>, String> {
    let mut buffer = Zeroizing::new(Vec::new());
    input
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut buffer)
        .map_err(|_| "Der Personal-UIA-Fakt konnte nicht aus stdin gelesen werden.")?;
    if buffer.len() > MAX_STDIN_BYTES {
        return Err("Der Personal-UIA-Fakt ist zu groß.".into());
    }
    let provided =
        std::str::from_utf8(&buffer).map_err(|_| "Der Personal-UIA-Fakt muss UTF-8-Text sein.")?;
    let mut body = Zeroizing::new(provided.replace("\r\n", "\n"));
    if !valid_fact_body(&body) {
        return Err("Der Personal-UIA-Fakt muss lesbarer Text ohne Zugangsdaten sein.".into());
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Ok(body)
}

fn checked_result_body(result: String) -> Result<Zeroizing<String>, HostError> {
    let body = Zeroizing::new(result);
    if body.len() > MAX_STDIN_BYTES
        || !body.ends_with('\n')
        || !valid_fact_body(&body)
        || body.chars().any(|ch| {
            matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}')
        })
    {
        return Err(HostError::Protocol(
            "Der verifizierte Ergebnisbericht kann nicht angezeigt werden.".into(),
        ));
    }
    Ok(body)
}

fn valid_fact_body(body: &str) -> bool {
    !body.trim().is_empty()
        && !body
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
        && redact(body) == body
}

#[derive(Serialize)]
struct Report {
    version: u8,
    state: &'static str,
    action: &'static str,
    instance: String,
    canonical_session: String,
    device: String,
    fact: String,
    fact_digest: ContentDigest,
    revision: NonZeroU64,
    #[serde(flatten)]
    term: ApprovalTerm,
    allow_canonical_readership: bool,
    model_route: Option<harw_session_host::uia_catalog::PersonalUiaModelRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result_source: Option<ResultSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    correction_code: Option<correction::CorrectionCode>,
    allow_corrections: bool,
}

impl Report {
    fn text(&self) -> String {
        let action = if self.action == "forget" {
            "Künftige Offenlegung wird widerrufen. Lokale Kopien dieses Fakts für das ausgewählte Gerät und diese Instanz werden entfernt. Frühere Modellantworten können den Inhalt weiterhin enthalten."
        } else if self.allow_canonical_readership {
            "Freigegebene Fakten können an das ausgewählte Modell gesendet und in Antworten für alle berechtigten Leser dieses kanonischen Gesprächs sichtbar werden."
        } else {
            "Der Widerruf stoppt künftige Verwendung. Bestehende Modellantworten können den Inhalt weiterhin enthalten."
        };
        let route = self.model_route.as_ref().map_or_else(
            || "–".to_owned(),
            |route| {
                format!(
                    "{} / {}",
                    route.provider.as_str().escape_default(),
                    route.model.as_str().escape_default()
                )
            },
        );
        let expiry = self.term.text();
        let result = self
            .result_source
            .as_ref()
            .map_or_else(String::new, |source| {
                let mut reference = source.reference();
                if let ResultSource::Cycle { reflection_epoch: Some(epoch), .. } = source {
                    reference.push_str(&format!(
                        "\nLokale Reflexion der Kennzahlen nach separater Bestätigung erlaubt. Koordinator-Epoche {epoch}."
                    ));
                }
                if let Some(preview) = &self.result_preview {
                    format!("{reference}\n{preview}")
                } else {
                    reference
                }
            });
        let confirmation = self.confirmation.as_ref().map_or_else(
            || "Bestätigte Änderung gespeichert.".to_owned(),
            |token| format!("Bestätigung für --confirm: {token}"),
        );
        let correction = if let Some(code) = &self.correction_code {
            format!("\nKorrekturcode: {}", code.as_str())
        } else if self.allow_corrections {
            "\nBei Bestätigung wird ein neuer Korrekturcode erstellt.".to_owned()
        } else {
            String::new()
        };
        let title = match self.action {
            "forget" => "Fakt vergessen",
            "grant-work-result" => "Freigabe der WorkDriver-Abschlussbestätigung",
            "grant-result" => "Freigabe des Intent-Cycle-Berichts",
            _ => "Faktfreigabe",
        };
        format!(
            "Personal UIA · {title}\nInstanz: {}\nGespräch: {}\nGerät: {}\nFakt: {} ({})\nRevision: {}\nModellroute: {route}{expiry}{result}{correction}\n{action}\n{confirmation}",
            self.instance.escape_default(),
            self.canonical_session.escape_default(),
            self.device.escape_default(),
            self.fact,
            self.fact_digest,
            self.revision,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use clap::Parser;

    #[derive(Parser)]
    struct MemoryCommand {
        #[command(flatten)]
        args: MemoryArgs,
    }

    #[test]
    fn inspect_requires_one_named_fact_without_confirmation() -> TestResult {
        let base = [
            "memory",
            "--device",
            "device-a",
            "--instance",
            "alice",
            "inspect",
        ];
        let parse = |tail: &[&str]| MemoryCommand::try_parse_from([base.as_slice(), tail].concat());
        let parsed = parse(&["--fact", "named-fact"]).map_err(ctx("inspect named fact"))?;
        assert!(
            matches!(parsed.args.action, MemoryAction::Inspect { fact } if fact == "named-fact")
        );
        assert!(parse(&[]).is_err());
        assert!(parse(&["--fact", "first", "--fact", "second"]).is_err());
        assert!(parse(&["--fact", "first", "--confirm", "unused"]).is_err());
        assert!(parse(&["--fact", "first", "--allow-corrections"]).is_err());
        Ok(())
    }

    #[test]
    fn forget_is_a_separate_explicit_memory_action() -> TestResult {
        let parsed = MemoryCommand::try_parse_from([
            "memory",
            "--device",
            "device-a",
            "--instance",
            "alice",
            "forget",
            "--fact",
            "named-fact",
            "--confirm",
            "fixture-confirmation",
        ])
        .map_err(ctx("parse exact forget"))?;
        assert!(matches!(
            parsed.args.action,
            MemoryAction::Forget { fact, confirm: Some(confirm) }
                if fact == "named-fact" && confirm == "fixture-confirmation",
        ));
        assert!(
            MemoryCommand::try_parse_from(["memory", "--device", "device-a", "forget"]).is_err()
        );
        assert!(!valid_fact_name(PERSONA_DISCLOSURE_SLOT));
        Ok(())
    }

    #[test]
    fn a_setup_disclosure_is_granted_or_revoked_and_never_both() -> TestResult {
        let base = ["memory", "--device", "device-a", "setup-disclosure"];
        let parse = |tail: &[&str]| {
            let args = [base.as_slice(), tail].concat();
            MemoryCommand::try_parse_from(args).map(|command| match command.args.action {
                MemoryAction::SetupDisclosure(request) => Some(request.change()),
                _ => None,
            })
        };
        let readers = "--allow-canonical-readership";
        let lasting = parse(&[readers]).map_err(ctx("lasting approval"))?;
        assert!(matches!(lasting, Some(Ok(Some(None)))));
        let dated = parse(&[readers, "--expires-at", "2026-12-13T23:59:00Z"])
            .map_err(ctx("dated approval"))?;
        assert!(matches!(dated, Some(Ok(Some(Some(_))))));
        let malformed =
            parse(&[readers, "--expires-at", "tomorrow"]).map_err(ctx("malformed approval"))?;
        assert!(matches!(malformed, Some(Err(_))));
        // The readers of the conversation are always confirmed on their own.
        let silent = parse(&[]).map_err(ctx("approval without readers"))?;
        assert!(matches!(silent, Some(Err(_))));
        let revoked = parse(&["--revoke", "--confirm", "code"]).map_err(ctx("revocation"))?;
        assert!(matches!(revoked, Some(Ok(None))));
        assert!(parse(&["--revoke", readers]).is_err());
        assert!(parse(&["--revoke", "--expires-at", "2026-12-13T23:59:00Z"]).is_err());
        assert!(parse(&["--fact", "named-fact", readers]).is_err());
        Ok(())
    }

    #[test]
    fn the_setup_slot_is_its_own_and_no_fact() {
        assert!(!valid_fact_name(SETUP_DISCLOSURE_SLOT));
        assert_ne!(SETUP_DISCLOSURE_SLOT, PERSONA_DISCLOSURE_SLOT);
        assert_ne!(SETUP_DISCLOSURE_SLOT, PERSONA_STANDING_SLOT);
    }

    #[test]
    fn a_confirmation_code_has_one_exact_form() {
        assert!(check_confirmation(None).is_ok());
        assert!(check_confirmation(Some(&"0a".repeat(32))).is_ok());
        for wrong in ["", "code", &"0A".repeat(32), &"0a".repeat(33)] {
            assert!(check_confirmation(Some(wrong)).is_err());
        }
    }

    #[test]
    fn parses_explicit_owner_review_and_bounds_stdin() -> TestResult {
        let grant = MemoryCommand::try_parse_from([
            "memory",
            "--device",
            "device-a",
            "--instance",
            "alice",
            "grant",
            "--fact",
            "named-fact",
            "--expires-at",
            "2026-12-13T23:59:00Z",
            "--allow-canonical-readership",
        ])
        .map_err(ctx("parse provision command"))?;
        assert!(matches!(
            grant.args.action,
            MemoryAction::Grant(GrantArgs {
                allow_canonical_readership: true,
                ..
            })
        ));
        let from_stdin =
            read_fact_body(b"first\r\nsecond".as_slice()).map_err(ctx("normalized stdin"))?;
        assert_eq!(from_stdin.as_str(), "first\nsecond\n");
        assert!(read_fact_body(&vec![b'a'; MAX_STDIN_BYTES + 1][..]).is_err());
        assert!(read_fact_body(b"   ".as_slice()).is_err());
        assert!(read_fact_body(b"invalid\0text".as_slice()).is_err());
        assert!(!valid_fact_name("../unrelated"));
        Ok(())
    }

    #[test]
    fn result_grant_requires_exact_source_and_has_independent_help() -> TestResult {
        let args = [
            "memory",
            "--device",
            "device-a",
            "grant-result",
            "--trigger",
            "trigger-a",
            "--work",
            "work-a",
            "--fact",
            "job-result",
            "--expires-at",
            "2026-12-13T23:59:00Z",
            "--allow-canonical-readership",
        ];
        let parsed = MemoryCommand::try_parse_from(args).map_err(ctx("parse result grant"))?;
        assert!(matches!(
            parsed.args.action,
            MemoryAction::GrantResult { trigger, work, grant, allow_reflection: false }
                if trigger == "trigger-a" && work == "work-a" && grant.fact == "job-result"
        ));
        let without_work = args
            .into_iter()
            .enumerate()
            .filter_map(|(index, arg)| (!matches!(index, 6 | 7)).then_some(arg));
        assert!(MemoryCommand::try_parse_from(without_work).is_err());
        match MemoryCommand::try_parse_from([
            "memory",
            "--device",
            "device-a",
            "grant-result",
            "--help",
        ]) {
            Err(error) => {
                assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
                assert!(error.to_string().contains("Liest kein stdin."));
            }
            Ok(_) => {
                return Err(crate::test_support::TestError::Unexpected(
                    "expected help".into(),
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn work_result_requires_a_distinct_review_and_preserves_existing_cycle_wire() -> TestResult {
        let args = [
            "memory",
            "--device",
            "device-a",
            "grant-work-result",
            "--work",
            "work-a",
            "--fact",
            "completed-work",
            "--expires-at",
            "2026-12-13T23:59:00Z",
            "--allow-canonical-readership",
        ];
        let command = MemoryCommand::try_parse_from(args).map_err(ctx("work receipt grant"))?;
        let MemoryAction::GrantWorkResult { work, mut grant } = command.args.action else {
            return Err(crate::test_support::TestError::Unexpected(
                "wrong result grant".into(),
            ));
        };
        let (id, _) = reviewed_result(&grant, &work).map_err(ctx("work receipt scope"))?;
        let cycle = ResultSource::Cycle {
            trigger: WorkId::try_from_str("trigger-a").map_err(ctx("fixture trigger"))?,
            work: id.clone(),
            reflection_epoch: None,
        };
        let receipt = ResultSource::WorkDriver {
            work: id,
            coordinator_epoch: NonZeroU64::MIN,
        };
        assert_eq!(
            serde_json::to_string(&cycle).map_err(ctx("cycle wire"))?,
            r#"{"trigger":"trigger-a","work":"work-a"}"#
        );
        assert_eq!(
            serde_json::to_string(&receipt).map_err(ctx("work wire"))?,
            r#"{"work":"work-a","coordinator_epoch":1}"#
        );
        assert_ne!(cycle.action(), receipt.action());
        assert!(receipt.reference().contains("work-a"));
        assert!(!receipt.reference().contains("trigger-a"));
        grant.allow_corrections = true;
        assert!(reviewed_result(&grant, &work).is_err());
        grant.allow_corrections = false;
        grant.allow_canonical_readership = false;
        assert!(reviewed_result(&grant, &work).is_err());
        assert!(MemoryCommand::try_parse_from(args.into_iter().chain(["--trigger", "x"])).is_err());
        assert!(
            MemoryCommand::try_parse_from(args.into_iter().filter(|x| *x != "work-a")).is_err()
        );
        Ok(())
    }

    #[test]
    fn verified_result_text_survives_the_disclosure_body_validator() -> TestResult {
        let result = harw_protocol::uia::AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN,
            sequence: NonZeroU64::MIN,
            verified_criteria: std::num::NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        let report =
            crate::personal_uia_result::report(ContentDigest::of(b"result fixture"), result);
        let body =
            checked_result_body(report.clone()).map_err(ctx("verified result disclosure"))?;
        assert_eq!(body.as_str(), report);
        assert!(body.contains("Owner acceptance remains outstanding."));
        Ok(())
    }

    #[test]
    fn result_preview_preserves_the_exact_safe_projection() -> TestResult {
        let result = "Status: abgeschlossener Auftrag\nVersuche: 1\n";
        let reviewed = checked_result_body(result.to_owned()).map_err(ctx("safe result"))?;
        assert_eq!(reviewed.as_str(), result);
        assert!(checked_result_body("fehlender Zeilenabschluss".into()).is_err());
        assert!(checked_result_body("Unsicherer Richtungswechsel \u{202e}\n".into()).is_err());
        assert!(checked_result_body("Unsichere Steuersequenz \u{001b}[2J\n".into()).is_err());
        assert!(checked_result_body(format!("{}\n", "x".repeat(MAX_STDIN_BYTES))).is_err());
        Ok(())
    }

    #[test]
    fn only_an_owner_device_can_keep_an_approval_as_long_as_its_send_grant() -> TestResult {
        let now = Timestamp::now();
        let after = |seconds: i64| {
            now.checked_add(SignedDuration::from_secs(seconds))
                .map_err(ctx("fixture time"))
        };
        let day = after(24 * 60 * 60)?;
        let later = after(48 * 60 * 60)?;
        let permanent = harw_session_host::uia_grants::UNTIL_REVOKED;
        let owner = |requested, send| resolve_expiry(true, now, requested, send);
        let other = |requested, send| resolve_expiry(false, now, requested, send);

        for send in [day, later, permanent] {
            // Exactly the send grant, never a duration from now.
            assert!(matches!(owner(None, send), Ok(expiry) if expiry == send));
            assert!(matches!(other(None, send), Err(HostError::Denied(_))));
            assert!(owner(Some(now), send).is_err());
            assert!(other(Some(now), send).is_err());
            assert!(matches!(other(Some(day), send), Ok(expiry) if expiry == day));
        }
        assert!(matches!(owner(Some(later), permanent), Ok(expiry) if expiry == later));
        assert!(owner(Some(permanent), later).is_err());
        assert!(owner(Some(later), day).is_err());
        assert!(other(Some(later), permanent).is_err());
        assert!(other(Some(permanent), permanent).is_err());

        // The shared limit for foreign recipients stays at 24 hours.
        assert!(check_expiry(now, day, permanent).is_ok());
        assert!(check_expiry(now, later, permanent).is_err());
        assert!(check_expiry(now, permanent, permanent).is_err());
        Ok(())
    }

    #[test]
    fn an_endless_approval_is_shown_as_until_revoked_and_a_dated_one_as_before() {
        use serde_json::json;

        let now = Timestamp::now();
        let row = |expiry| with_term(json!({"revision": 1}), expiry);
        assert_eq!(row(Some(now)), json!({"revision": 1, "expires_at": now}));
        assert_eq!(row(None), json!({"revision": 1, "expires_at": null}));
        let permanent = Some(harw_session_host::uia_grants::UNTIL_REVOKED);
        assert_eq!(
            row(permanent),
            json!({"revision": 1, "expires_at": null, "until_revoked": true})
        );
        assert_eq!(ApprovalTerm(Some(now)).text(), format!("\nAblauf: {now}"));
        assert!(ApprovalTerm(None).text().is_empty());
        let text = ApprovalTerm(permanent).text();
        assert!(text.contains("bis zum Widerruf") && !text.contains("9999"));
    }

    #[test]
    fn a_missing_expiry_is_no_error_but_a_malformed_one_is() -> TestResult {
        let base = ["memory", "--device", "device-a"];
        let common = ["--fact", "named-fact", "--allow-canonical-readership"];
        for action in [
            vec!["grant"],
            vec!["grant-result", "--trigger", "trigger-a", "--work", "work-a"],
            vec!["grant-work-result", "--work", "work-a"],
        ] {
            let parse = |tail: &[&str]| {
                let args = [base.as_slice(), action.as_slice(), common.as_slice(), tail].concat();
                MemoryCommand::try_parse_from(args).map(|command| match command.args.action {
                    MemoryAction::Grant(grant)
                    | MemoryAction::GrantResult { grant, .. }
                    | MemoryAction::GrantWorkResult { grant, .. } => Some(grant.expiry()),
                    _ => None,
                })
            };
            let undated = parse(&[]).map_err(ctx("undated grant"))?;
            assert!(matches!(undated, Some(Ok(None))));
            let dated =
                parse(&["--expires-at", "2026-12-13T23:59:00Z"]).map_err(ctx("dated grant"))?;
            assert!(matches!(dated, Some(Ok(Some(_)))));
            let malformed = parse(&["--expires-at", "tomorrow"]).map_err(ctx("malformed grant"))?;
            assert!(matches!(malformed, Some(Err(_))));
        }
        Ok(())
    }
}
