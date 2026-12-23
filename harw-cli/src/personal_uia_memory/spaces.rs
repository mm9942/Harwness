//! Explicit per-device mounts and single-destination mutations. Hosted,
//! local and private profiles are disjoint sealed stores. Only a hosted
//! profile is reachable from a gateway, and only by exact record selector.
//! Memory for several assistants of the owner is a further store of its own.

mod backup;
pub(crate) use backup::{
    WholeMemory, check_whole_memory, export_whole_memory, restore_whole_memory, whole_memory,
};
mod clients;
pub(crate) use clients::{fact_shown, install_memory, promote_note_for};
pub(crate) mod ending;
mod inference;
mod learning;
pub(crate) use learning::{Finding, Kept, RememberDirective, keep_finding};
mod local;
pub(crate) use local::service as local_conversations;
mod model;
mod mounts;
mod mutations;
mod profile;
mod recall;
mod remote;
#[cfg(feature = "onion-internal-probe")]
pub(crate) use remote::MemorySource;
mod retention;
mod settings;
mod shared;
#[cfg(test)]
pub(crate) use shared::{LessonCopy, LessonDestination};
pub(crate) use shared::{
    SharedAuthor, SharedChange, SharedLessons, SharedRecord, SharedWithdrawal,
    shared_lesson_receipt, shared_lessons, shared_withdraw, shared_write,
};
mod store;
mod temporary;
mod transfer;

#[cfg(test)]
mod tests;

use std::{fs::File, num::NonZeroU64, ops::Deref, path::Path};

use clap::{Args, Subcommand, ValueEnum};
use harw_memory::routing::federation::RecordSelector;
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    cli::GlobalArgs,
    personal_uia_grant::Target,
    personal_uia_provision::{INVALID_CONFIRMATION, STORAGE_ERROR},
};

use super::{MemoryRecord, observation_processor, valid_fact_name, with_term};
use model::{Identity, Namespace, State, digest, unavailable};

pub(crate) use recall::{
    MAX_WORK_RECORD_BYTES, WorkAuthority, review_work_records, with_background_records,
    work_records_stand,
};
pub(crate) use recall::{
    OutreachFact, SetupMemory, SpaceSelection, outreach_fact_stands, outreach_offers, setup_memory,
    with_outreach_fact,
};

#[derive(Args, Debug)]
pub(super) struct SpaceArgs {
    /// Lokale und private Speicher sind am Gateway nicht abrufbar.
    #[arg(
        long = "memory-mode",
        value_enum,
        default_value = "hosted",
        global = true
    )]
    mode: Mode,
    /// Stabile ID je Änderung, auch bei erneutem Abruf der Bestätigung.
    #[arg(long, global = true)]
    mutation_id: Option<String>,
    /// Bestätigungscode aus der Vorschau mit unveränderten Daten.
    #[arg(long, global = true)]
    confirm: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// Kanonische Instanz mit gesonderter Freigabe je Ziel.
    Hosted,
    /// Nur der lokale Betreiber auf diesem Knoten. Keine Synchronisation.
    Local,
    /// Abgetrennter Speicher ohne Netzzugriff, ausschließlich lokale GGUF-Inferenz.
    Private,
}

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    /// Begrenzte Speicherverwaltung für dieses Owner-Gerät freigeben.
    #[command(subcommand)]
    Clients(clients::Command),
    /// Einzelne Speicher auf getrennten, authentifizierten Internal-Diensten freigeben.
    #[command(subcommand)]
    Remote(remote::Command),
    /// Gemeinsame Speicher für ausgewählte eigene Assistenten und deren Rechte.
    #[command(subcommand)]
    Shared(shared::Command),
    /// Benanntes Speicherprofil eines Gesprächs anzeigen oder festlegen. Gibt kein Recht dazu.
    #[command(subcommand)]
    Profile(profile::Command),
    /// Lernen, Aufbewahrung und Prüferinnerung je Speicher. Ändert keine Berechtigung.
    #[command(subcommand)]
    Settings(settings::Command),
    /// Abgelaufene Einträge und Gesprächsschritte dieses Speichers jetzt entfernen.
    Maintain,
    /// Aktives Profil, Speicherorte und Verfügbarkeit ohne Faktinhalte.
    Status,
    /// Lokale Prüfung einer einzelnen Revision und ihrer Herkunft.
    Inspect(Selector),
    /// Genau einen freigegebenen Fakt lokal anzeigen.
    Read(Selector),
    /// Lokale Frage aus stdin. Bestätige jeweils die genauen Quellen und das Modell.
    Ask(inference::Ask),
    /// Temporärer Chat im Terminal. Kein Verlauf, keine Erinnerung, endet mit dem Programm.
    Temporary(temporary::Temporary),
    /// Lokale, freigegebene Frage und Antwort erneut lesen.
    ShowTurn {
        #[arg(long)]
        turn: String,
    },
    /// Inhalte eines lokalen Gesprächsschrittes und seiner Fortsetzungen entfernen.
    ForgetTurn {
        #[arg(long)]
        turn: String,
    },
    /// Lokale Gesprächsliste ohne Textinhalte.
    History {
        #[arg(long)]
        thread: String,
    },
    /// Bereits vertrauenswürdige Projekt-Schlüssel und aktive Profilquelle anzeigen.
    Sources,
    /// Einen vorhandenen Projekt- oder Profilfakt schreibgeschützt aktivieren.
    Mount(mounts::Mount),
    /// Lokale Stichwortsuche aus stdin, erst nach Lesefreigabe je Treffer.
    Search {
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=8))]
        limit: u8,
    },
    /// Einen isolierten, anfangs leeren Speicher anlegen.
    Create {
        #[arg(long)]
        space: String,
        /// Nur einzeln freigegebene Datensätze für ausgewählte Geräte.
        #[arg(long)]
        shared: bool,
    },
    /// Lesequellen und höchstens ein Schreibziel festlegen. Fehlt eine Angabe, bleibt sie leer.
    Select {
        #[arg(long, value_delimiter = ',')]
        read: Vec<String>,
        #[arg(long)]
        write: Option<String>,
        /// Aktuelle Profilrevision, beim ersten Mal 0.
        #[arg(long)]
        expected_revision: u64,
    },
    /// Eine Berechtigung erteilen. Lesen, Schreiben und Weitergabe sind getrennt.
    Grant {
        #[command(flatten)]
        scope: GrantScope,
        /// Absoluter RFC-3339-Ablauf. Im gehosteten Speicher gilt die Berechtigung ohne Angabe
        /// bis zum Ende der aktuellen Gerätefreigabe. Lokale und private Speicher brauchen einen
        /// Zeitpunkt innerhalb von 24 Stunden.
        #[arg(long)]
        expires_at: Option<String>,
        #[arg(long)]
        allow_canonical_readership: bool,
        /// Nur für eine einzeln geprüfte, unbedenkliche Kontaktaufnahme oder für einzeln
        /// freigegebene Hintergrundarbeit.
        #[arg(long)]
        allow_background: bool,
    },
    /// Eine bestehende Berechtigung und abhängige Verwendungen widerrufen.
    Revoke(GrantScope),
    /// Einziger autorisierter Zielort. UTF-8-Fakt aus stdin, kein automatisches Ausweichziel.
    Write {
        #[command(flatten)]
        selector: Selector,
        /// Aktuelle Faktrevision, beim Anlegen 0.
        #[arg(long)]
        expected_revision: u64,
        /// Geprüfte Herleitung aus quelle:fakt,quelle:fakt. Benötigt eigene Transferrechte.
        #[arg(long)]
        derived_from: Option<String>,
    },
    /// Genau einen Fakt nach Vorschau als getrennte Kopie an einen anderen Speicherort übertragen.
    Transfer(transfer::Transfer),
    /// Inhalt und abgeleitete Kopien entfernen, Revisionssperre behalten.
    Forget {
        #[command(flatten)]
        selector: Selector,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Zugriff und Änderungen für den angegebenen Speicher aussetzen oder wieder erlauben.
    Availability {
        #[arg(long)]
        space: String,
        #[arg(long, action = clap::ArgAction::Set)]
        online: bool,
    },
    /// Schlüssel eines Speichers anzeigen oder erneuern.
    #[command(subcommand)]
    Custody(backup::CustodyCommand),
    /// Verschlüsselte Sicherung anlegen, prüfen oder wiederherstellen.
    #[command(subcommand)]
    Backup(backup::Command),
}

#[derive(Debug, Args, Serialize)]
struct Selector {
    #[arg(long)]
    space: String,
    #[arg(long)]
    fact: String,
}

impl Selector {
    fn checked(&self) -> Result<RecordSelector, HostError> {
        let selector = RecordSelector {
            space: self.space.clone(),
            fact: self.fact.clone(),
        };
        selector.valid().then_some(selector).ok_or_else(unavailable)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Right {
    Read,
    Write,
    Inference,
    Outreach,
    Derive,
    /// Nutzung durch genau ein Modell auf dem Gerät. Erteilt nur das Gerät selbst.
    DeviceInference,
    /// Nutzung durch einzeln freigegebene Hintergrundarbeit des Assistenten.
    Work,
}

#[derive(Debug, Clone, PartialEq, Eq, Args, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantScope {
    #[arg(long, value_enum)]
    right: Right,
    #[arg(long)]
    space: String,
    /// Für alle Rechte außer dem Schreibrecht erforderlich.
    #[arg(long)]
    fact: Option<String>,
    /// Für Ableitungen der exakt benannte Zielspeicher. Beim Widerruf einer Nutzung auf dem Gerät
    /// die Kennung des Modells aus inspect.
    #[arg(long)]
    destination: Option<String>,
}

/// Whose memory this is. A device without an installed assistant has neither
/// a record nor a membership, and none is ever made up for it.
#[derive(Clone, Copy)]
enum MemoryOwner<'a> {
    Installed {
        catalog: &'a PersonalUiaRecord,
        member: &'a VerifiedUserMembership,
    },
    /// Local and private stores only.
    Device(&'a local::DeviceOwner),
}

struct Context<'a> {
    home: &'a Path,
    instance: &'a File,
    owner: MemoryOwner<'a>,
    identity: Identity,
    send: Option<&'a PersonalUiaGrantState>,
    /// Revision and expiry of the device grant that is live for this operation.
    /// A grant without its own 24 hour limit works only with this revision.
    device_grant: Option<(NonZeroU64, Timestamp)>,
    processor: Option<&'a str>,
    source_epoch: Option<NonZeroU64>,
    now: Timestamp,
}

/// The same context with the record and membership of an installed assistant.
/// Hosted stores, shares and disclosures exist only for this one.
struct Installed<'c, 'a> {
    catalog: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    scope: &'c Context<'a>,
}

impl<'a> Deref for Installed<'_, 'a> {
    type Target = Context<'a>;

    fn deref(&self) -> &Self::Target {
        self.scope
    }
}

impl<'a> Context<'a> {
    fn installed(&self) -> Result<Installed<'_, 'a>, HostError> {
        match self.owner {
            MemoryOwner::Installed { catalog, member } => Ok(Installed {
                catalog,
                member,
                scope: self,
            }),
            MemoryOwner::Device(_) => Err(HostError::Revoked),
        }
    }

    /// Name of the assistant for reports. It proves nothing.
    fn instance_label(&self) -> &str {
        match self.owner {
            MemoryOwner::Installed { catalog, .. } => catalog.instance.instance_id.as_str(),
            MemoryOwner::Device(owner) => owner.verified().instance.instance_id.as_str(),
        }
    }

    /// Node whose disk holds the store.
    fn storage_node(&self) -> &str {
        match self.owner {
            MemoryOwner::Installed { catalog, .. } => catalog.coordinator_node.as_str(),
            MemoryOwner::Device(owner) => owner.node().as_str(),
        }
    }

    #[cfg(test)]
    fn record(&self) -> &'a PersonalUiaRecord {
        match self.owner {
            MemoryOwner::Installed { catalog, .. } => catalog,
            MemoryOwner::Device(_) => panic!("a device owner has no record"),
        }
    }

    #[cfg(test)]
    fn holder(&self) -> &'a VerifiedUserMembership {
        match self.owner {
            MemoryOwner::Installed { member, .. } => member,
            MemoryOwner::Device(_) => panic!("a device owner has no membership"),
        }
    }
}

impl Action {
    fn readonly(&self) -> bool {
        if let Self::Remote(command) = self {
            return command.readonly();
        }
        if let Self::Shared(command) = self {
            return command.readonly();
        }
        if let Self::Profile(command) = self {
            return command.readonly();
        }
        if let Self::Settings(command) = self {
            return command.readonly();
        }
        matches!(
            self,
            Self::Status
                | Self::Clients(clients::Command::Status)
                | Self::Read(_)
                | Self::Inspect(_)
                | Self::Search { .. }
                | Self::Sources
                | Self::ShowTurn { .. }
                | Self::History { .. }
                | Self::Custody(backup::CustodyCommand::Status { .. })
                | Self::Backup(backup::Command::Verify { .. })
        )
    }

    /// Whether this works on the store of all own assistants.
    fn on_shared_store(&self) -> bool {
        match self {
            Self::Shared(_) => true,
            Self::Custody(command) => command.shared_store(),
            Self::Backup(command) => command.shared_store(),
            _ => false,
        }
    }

    /// Writing a backup only reads the store.
    fn changes_store(&self) -> bool {
        !matches!(self, Self::Backup(command) if !command.restores())
    }

    fn permitted_while_paused(&self) -> bool {
        if let Self::Remote(command) = self {
            return command.cleanup();
        }
        if let Self::Shared(command) = self {
            return command.permitted_while_paused();
        }
        if let Self::Profile(command) = self {
            return command.readonly();
        }
        if let Self::Settings(command) = self {
            return command.readonly();
        }
        matches!(
            self,
            Self::Status
                | Self::Maintain
                | Self::Clients(
                    clients::Command::Status
                        | clients::Command::Revoke
                        | clients::Command::Unproject(_)
                )
                | Self::Inspect(_)
                | Self::Revoke(_)
                | Self::Forget { .. }
                | Self::ForgetTurn { .. }
                | Self::Custody(backup::CustodyCommand::Status { .. })
                | Self::Backup(
                    backup::Command::Verify { .. }
                        | backup::Command::CreateRecoveryKey { .. }
                        | backup::Command::Create { .. }
                )
        )
    }

    /// Operations that can create or use a grant bound to the device grant.
    /// Withdrawal, cleanup and status must work without any device grant.
    fn uses_device_grant(&self) -> bool {
        match self {
            Self::Read(_)
            | Self::Search { .. }
            | Self::Write { .. }
            | Self::Transfer(_)
            | Self::Grant { .. } => true,
            Self::Remote(command) => !command.cleanup(),
            _ => false,
        }
    }

    fn discloses(&self) -> bool {
        matches!(
            self,
            Self::Grant {
                scope: GrantScope {
                    right: Right::Inference | Right::Outreach | Right::Work,
                    ..
                },
                ..
            }
        )
    }
}

/// The only space operations of the guided setup. It cannot share a space,
/// grant access to a record or read stdin.
pub(crate) enum SetupSpace<'a> {
    Status,
    Create {
        space: &'a str,
    },
    Select {
        read: Vec<String>,
        write: Option<String>,
        expected_revision: u64,
    },
}

/// Same checks, preview and confirmation as the native command. Starts its
/// own runtime and must not be called on a thread which already drives one.
pub(crate) fn setup_space(
    home: &Path,
    device: &str,
    instance: &str,
    operation: SetupSpace<'_>,
    mutation: Option<&str>,
    confirm: Option<&str>,
) -> Result<Value, String> {
    let action = match operation {
        SetupSpace::Status => Action::Status,
        SetupSpace::Create { space } => Action::Create {
            space: space.to_owned(),
            shared: false,
        },
        SetupSpace::Select {
            read,
            write,
            expected_revision,
        } => Action::Select {
            read,
            write,
            expected_revision,
        },
    };
    run(
        &GlobalArgs {
            home: Some(home.to_path_buf()),
            ..GlobalArgs::default()
        },
        device,
        Some(instance),
        &SpaceArgs {
            mode: Mode::Hosted,
            mutation_id: mutation.map(str::to_owned),
            confirm: confirm.map(str::to_owned),
            action,
        },
        || Err(STORAGE_ERROR.into()),
    )
}

pub(super) fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    args: &SpaceArgs,
    read_grant: impl FnOnce() -> Result<Zeroizing<String>, String>,
) -> Result<Value, String> {
    // Before every check of a stored change: this chat stores nothing.
    if let Action::Temporary(query) = &args.action {
        return temporary::run(global, device, instance, args, query);
    }
    if args.action.readonly() {
        if args.mutation_id.is_some() || args.confirm.is_some() {
            return Err("Diese Abfrage akzeptiert keine Änderungs-ID oder Bestätigung.".into());
        }
    } else if !args.mutation_id.as_deref().is_some_and(valid_fact_name) {
        return Err(
            "Gib eine stabile --mutation-id aus Kleinbuchstaben, Zahlen und Bindestrichen an."
                .into(),
        );
    }
    if args
        .confirm
        .as_ref()
        .is_some_and(|v| v.len() != 64 || !v.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(INVALID_CONFIRMATION.into());
    }
    if let Action::Transfer(command) = &args.action {
        command.check(args.mode)?;
    }
    if args.mode != Mode::Hosted && matches!(args.action, Action::Clients(_)) {
        return Err("Für lokale und private Speicher gibt es keine Gerätefreigabe.".into());
    }
    if args.mode != Mode::Hosted && args.action.on_shared_store() {
        return Err("Gemeinsame Speicher gibt es nur im gehosteten Modus.".into());
    }
    if args.mode != Mode::Hosted && args.action.discloses() {
        return Err(
            "Lokale Speicher sind für das kanonische Gespräch und Hintergrundkontakt gesperrt."
                .into(),
        );
    }
    if args.mode == Mode::Hosted
        && matches!(
            args.action,
            Action::Ask(_)
                | Action::History { .. }
                | Action::ShowTurn { .. }
                | Action::ForgetTurn { .. }
                | Action::Settings(settings::Command::Transcript { .. })
        )
    {
        return Err("Diese Gesprächsoperation erfordert den lokalen oder privaten Modus.".into());
    }
    if args.mode == Mode::Private
        && (matches!(args.action, Action::Remote(_))
            || matches!(&args.action, Action::Ask(query) if query.uses_sources()))
    {
        return Err(remote::NOT_PRIVATE.into());
    }
    // Never hold membership, grant, catalog or file locks while waiting for stdin.
    let body = if matches!(&args.action, Action::Remote(c) if c.input())
        || matches!(&args.action, Action::Shared(c) if c.input())
        || matches!(
            args.action,
            Action::Write { .. } | Action::Ask(_) | Action::Search { .. }
        ) {
        Some(read_grant()?)
    } else {
        None
    };
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device).map_err(|_| "Ungültige Geräte-ID.")?;
    if let Action::Transfer(command) = &args.action
        && !command.hosted()
    {
        return transfer::on_device(&home, &device, instance, args, command);
    }
    #[cfg(feature = "onion-internal-probe")]
    let mut remote_pins = None;
    #[cfg(feature = "onion-internal-probe")]
    if let Action::Remote(command) = &args.action
        && !command.cleanup()
    {
        let body = body.as_deref().map(String::as_str);
        match remote::prepare(&home, &device, instance, args, command, body)? {
            remote::Prepared::Done(report) => return Ok(report),
            remote::Prepared::Pinned(pins) if args.mode == Mode::Hosted => remote_pins = Some(pins),
            remote::Prepared::Pinned(pins) => {
                return local::with_live(
                    &home,
                    &device,
                    instance,
                    args.mode,
                    &args.action,
                    |context, namespace, confirmation, check| {
                        execute(context, namespace, args, body, confirmation, || {
                            if !pins.current() {
                                return Err(HostError::Revoked);
                            }
                            check()
                        })
                    },
                );
            }
        }
    }
    if args.mode != Mode::Hosted {
        return local::run(
            &home,
            &device,
            instance,
            args,
            body.as_deref().map(String::as_str),
        );
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    let enroll = matches!(args.action, Action::Clients(clients::Command::Share { .. }));
    let work = |directory: &File, catalog: &PersonalUiaRecord, source_epoch| {
        require_host(&home, catalog, &args.action)?;
        let member = target.member();
        require_owner(target.remote_dir(), member)?;
        if enroll {
            crate::personal_uia_grant::require_delegate_owner(target.remote_dir(), member)?;
        }
        let send = (args.action.discloses() || enroll)
            .then(|| target.current_send_grant())
            .transpose()?;
        if enroll
            && !send.as_ref().is_some_and(|grant| {
                grant
                    .capabilities
                    .contains(&harw_protocol::uia::AssistantCapability::Discover)
            })
        {
            return Err(HostError::Revoked);
        }
        let device = if send.is_none() && args.action.uses_device_grant() {
            live_device_grant(&target)?
        } else {
            None
        };
        let held = send.as_ref().or(device.as_ref());
        // The shared store belongs to no assistant. The selected one only acts.
        let shared = args
            .action
            .on_shared_store()
            .then(|| shared::root(target.remote_dir()))
            .transpose()?;
        let directory = shared.as_ref().unwrap_or(directory);
        let apply = || {
            let route = send
                .as_ref()
                .filter(|_| args.action.discloses())
                .map(|_| observation_processor(&home, &target, catalog))
                .transpose()?;
            let context = Context {
                home: &home,
                instance: directory,
                owner: MemoryOwner::Installed { catalog, member },
                identity: Identity::from_member(member),
                send: send.as_ref(),
                device_grant: held.map(|grant| (grant.revision, grant.expires_at)),
                processor: route.as_deref(),
                source_epoch,
                now: Timestamp::now(),
            };
            let namespace = match &shared {
                Some(_) => Namespace::shared(catalog, member)?,
                None => Namespace::new(catalog, member, args.mode)?,
            };
            let confirmation_scope =
                digest(&(target.profile_name(), target.directory_identity()?, catalog))?;
            let recheck = || {
                require_host(&home, catalog, &args.action)?;
                require_owner(target.remote_dir(), member)?;
                if enroll {
                    crate::personal_uia_grant::require_delegate_owner(target.remote_dir(), member)?;
                }
                #[cfg(feature = "onion-internal-probe")]
                if remote_pins.as_ref().is_some_and(|pins| !pins.current()) {
                    return Err(HostError::Revoked);
                }
                if let Some(root) = &shared {
                    shared::require_root(target.remote_dir(), root)?;
                }
                if let Some(expected) = &route {
                    if &observation_processor(&home, &target, catalog)? != expected {
                        return Err(HostError::Revoked);
                    }
                }
                Ok(())
            };
            if let Action::Transfer(command) = &args.action {
                return transfer::with_hosted(
                    &context,
                    &namespace,
                    target.profile_name(),
                    args,
                    command,
                    confirmation_scope,
                    &recheck,
                );
            }
            execute(
                &context,
                &namespace,
                args,
                body.as_deref().map(String::as_str),
                confirmation_scope,
                recheck,
            )
        };
        match held {
            Some(current) if enroll => target.with_current_work_grant(
                source_epoch.ok_or(HostError::Revoked)?,
                current.revision,
                current.expires_at,
                apply,
            ),
            Some(current) => target.with_current_recall_grant(current, apply),
            None => apply(),
        }
    };
    if enroll || matches!(&args.action, Action::Remote(c) if !c.cleanup()) {
        target.with_current_work_directory_at_live_epoch(|directory, _, catalog, epoch| {
            work(directory, catalog, Some(epoch))
        })
    } else {
        target.with_current_work_directory(|directory, catalog| work(directory, catalog, None))
    }
    .map_err(|error| error.to_string())
}

/// Sample the device grant for an operation that also works without one. The
/// caller holds the policy, membership and catalog guards but no memory store.
fn live_device_grant(target: &Target) -> Result<Option<PersonalUiaGrantState>, HostError> {
    match target.current_send_grant() {
        Ok(grant) => Ok(Some(grant)),
        Err(HostError::Revoked) => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_owner(remote: &Path, member: &VerifiedUserMembership) -> Result<(), HostError> {
    let device = crate::personal_uia_grant::active_device(remote, member)?;
    if device.tier != harw_types::PermissionTier::Owner {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn require_host(
    home: &Path,
    catalog: &PersonalUiaRecord,
    action: &Action,
) -> Result<(), HostError> {
    if !crate::personal_uia_lifecycle::hosted_here(home, catalog)
        || (!catalog.is_active() && !action.permitted_while_paused())
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

/// Key and request digest of a change, bound to its exact action and text.
fn change_identity(
    context: &Context<'_>,
    namespace: &Namespace,
    args: &SpaceArgs,
    body: Option<&str>,
) -> Result<(String, ContentDigest), HostError> {
    let id = args
        .mutation_id
        .as_deref()
        .filter(|id| valid_fact_name(id))
        .ok_or_else(unavailable)?;
    let key = digest(&("uia-space-mutation/v1", namespace, id))?.to_string();
    // The action of a transfer names the exact source revision. Without its
    // text the receipt is still found after the source is gone.
    let body = body.filter(|_| !matches!(args.action, Action::Transfer(_)));
    let request = digest(&(
        "uia-space-request/v1",
        namespace,
        &context.identity,
        id,
        &args.action,
        body.map(|text| ContentDigest::of(text.as_bytes())),
    ))?;
    // Several assistants use one shared store. The same mutation of another
    // one is a different request and never a replay.
    let request = if namespace.shared {
        let own = context.installed()?;
        digest(&("uia-shared-request/v1", request, &own.catalog.instance))?
    } else {
        request
    };
    Ok((key, request))
}

/// The answer for a change that this store already has. None if it is new.
fn replay(
    state: &State,
    args: &SpaceArgs,
    id: &str,
    key: &str,
    request: ContentDigest,
) -> Result<Option<Value>, HostError> {
    let Some(receipt) = state.receipts.get(key) else {
        return Ok(None);
    };
    if receipt.request != request
        || args
            .confirm
            .as_ref()
            .is_some_and(|token| token != &receipt.confirmation)
    {
        return Err(HostError::Denied(
            "Die Änderungs-ID ist bereits anders belegt.".into(),
        ));
    }
    // Return only the original receipt. Never re-release content or
    // reconstruct an approval that may already have been withdrawn.
    Ok(Some(
        json!({"state": "replayed", "mutation_id": id, "revision": receipt.revision,
            "record_revision": receipt.record_revision, "receipt": receipt.request }),
    ))
}

fn execute(
    context: &Context<'_>,
    namespace: &Namespace,
    args: &SpaceArgs,
    body: Option<&str>,
    confirmation_scope: ContentDigest,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    execute_with(
        context,
        namespace,
        args,
        body,
        confirmation_scope,
        None,
        recheck,
    )
}

/// `incoming` is the proved source of a transfer and only that.
fn execute_with(
    context: &Context<'_>,
    namespace: &Namespace,
    args: &SpaceArgs,
    body: Option<&str>,
    confirmation_scope: ContentDigest,
    incoming: Option<&transfer::Incoming>,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<Value, HostError> {
    // These work even if the local store itself cannot be read.
    if let Action::Backup(command) = &args.action
        && !command.uses_store()
    {
        return backup::detached(context, namespace, args, confirmation_scope, recheck);
    }
    let commit = args.confirm.is_some();
    let mut store = store::Store::open(
        context.instance,
        namespace,
        commit && args.action.changes_store(),
    )?;
    let mut state = match store.read() {
        Err(error) if matches!(&args.action, Action::Backup(c) if c.restores()) => {
            return Err(backup::unreadable(error));
        }
        result => result?,
    };
    if args.action.readonly() {
        let reply = match &args.action {
            Action::Clients(clients::Command::Status) => state.client_status(context)?,
            Action::Search { limit } => {
                state.search(context, body.ok_or_else(unavailable)?, *limit)?
            }
            Action::Sources => mounts::sources(context, namespace.mode)?,
            Action::Shared(command) => state.view_shared(context, command)?,
            Action::Profile(command) => state.view_profile(context, command)?,
            Action::Settings(_) => state.view_settings(context)?,
            Action::Custody(_) => backup::custody_status(context, namespace, &state)?,
            _ => state.read_command(context, &args.action)?,
        };
        store.current()?;
        recheck()?;
        return Ok(reply);
    }
    if !args.action.changes_store() {
        return backup::create(
            context,
            namespace,
            &store,
            state,
            args,
            confirmation_scope,
            recheck,
        );
    }
    let id = args.mutation_id.as_deref().ok_or_else(unavailable)?;
    let (key, request) = change_identity(context, namespace, args, body)?;
    if let Some(mut reply) = replay(&state, args, id, &key, request)? {
        // The change of the key is done. Only its clean-up may still be open.
        if commit && matches!(args.action, Action::Custody(_)) {
            recheck()?;
            reply["previous_key_removed"] = json!(store.retire_keys().unwrap_or(false));
        }
        return Ok(reply);
    }
    let mounted = match &args.action {
        Action::Mount(mount) => Some(mount.probe(context, namespace.mode)?),
        _ => None,
    };
    let projects = match &args.action {
        Action::Clients(command) => state.review_projects(context, command)?,
        _ => Vec::new(),
    };
    let recipient = match &args.action {
        Action::Shared(command) => command.recipient(context)?,
        _ => None,
    };
    let rotation = match &args.action {
        Action::Custody(_) => Some(store.review_rotation(&state)?),
        _ => None,
    };
    let restore = match &args.action {
        Action::Backup(command) => Some(backup::load(context, namespace, command)?),
        _ => None,
    };
    // Preview and confirmation of a bound grant name the same device grant. A
    // dated grant that has none keeps its token.
    let bound = match &args.action {
        Action::Grant { expires_at, .. } => {
            mutations::space_expiry(context, namespace.mode, expires_at.as_deref())?.1
        }
        _ => None,
    };
    let token = digest(&(
        "uia-space-review/v1",
        &mounted,
        context.source_epoch,
        request,
        confirmation_scope,
        state.revision,
        store.head(),
        context.processor,
        context
            .send
            .map(|s| (s.revision, s.expires_at))
            .or(context.device_grant.filter(|_| bound.is_some())),
    ))?
    .to_string();
    let token = if projects.is_empty() {
        token
    } else {
        digest(&("uia-client-project-review/v1", token, &projects))?.to_string()
    };
    // The owner approves this exact recipient and processor, or this author.
    let token = match (&args.action, &recipient) {
        (Action::Shared(_), Some(to)) => {
            digest(&("uia-shared-review/v1", token, &to.record, &to.pin))?.to_string()
        }
        (Action::Shared(command), None) if command.input() => {
            let own = context.installed()?;
            digest(&("uia-shared-review/v1", token, own.catalog))?.to_string()
        }
        _ => token,
    };
    // The token already names the exact head that a restore replaces.
    let token = if let Some((_, target, _)) = &rotation {
        digest(&("uia-space-rotation-review/v1", token, target))?.to_string()
    } else if let Some(loaded) = &restore {
        digest(&("uia-space-restore-review/v1", token, loaded.section.digest))?.to_string()
    } else {
        token
    };
    if args.confirm.as_ref().is_some_and(|value| value != &token) {
        return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
    }
    // A restore drops every receipt and needs no room for its own.
    if restore.is_none()
        && !state.make_room(
            1 + projects.len(),
            matches!(&args.action, Action::Remote(c) if c.cleanup())
                || matches!(&args.action, Action::Shared(c) if c.cleanup())
                || matches!(
                    args.action,
                    Action::Revoke(_)
                        | Action::Forget { .. }
                        | Action::ForgetTurn { .. }
                        | Action::Maintain
                        | Action::Clients(
                            clients::Command::Revoke | clients::Command::Unproject(_)
                        )
                ),
        )
    {
        return Err(HostError::Busy(
            "Belegspeicher voll. Widerrufe oder lösche zuerst nicht mehr benötigte Freigaben."
                .into(),
        ));
    }
    let next = restore
        .as_ref()
        .map_or(0, |loaded| loaded.section.revision)
        .max(state.revision)
        .checked_add(1)
        .and_then(NonZeroU64::new)
        .ok_or_else(unavailable)?;
    let outcome = match &args.action {
        Action::Clients(command) => {
            state.change_clients(context, command, next, confirmation_scope, &projects)?
        }
        Action::Shared(command) => {
            state.change_shared(context, command, body, next, commit, recipient.as_ref())?
        }
        Action::Transfer(command) => {
            state.receive(context, command, incoming.ok_or_else(unavailable)?, commit)?
        }
        Action::Custody(_) => backup::review(rotation.ok_or_else(unavailable)?),
        Action::Backup(_) => {
            let loaded = restore.ok_or_else(unavailable)?;
            let (merged, outcome) = backup::merge(context, namespace, state, loaded, next, commit)?;
            state = merged;
            outcome
        }
        _ => {
            let outcome =
                state.apply(context, &args.action, body, next, commit, mounted.as_ref())?;
            if commit && let Action::Grant { scope, .. } = &args.action {
                state.settle_proposal(&context.identity, scope);
            }
            outcome
        }
    };
    let mut report = json!({
        "state": if commit { "applied" } else { "preview" },
        "instance": context.instance_label(),
        "device": context.identity.device().as_str(), "mode": args.mode, "operation": args.action,
        "mutation_id": id, "revision": next, "record_revision": outcome.record_revision,
        "processor": context.processor, "receipt": request, "details": outcome.details,
    });
    if args.action.discloses() {
        let own = context.installed()?;
        report["model"] = json!(own.catalog.model_route);
        report["canonical_session"] = json!(own.catalog.canonical_session);
    }
    if !commit {
        report["confirmation"] = json!(token);
        return Ok(report);
    }
    state.revision = next.get();
    state.previous = store.head();
    state.receipts.insert(
        key,
        model::Receipt {
            request,
            confirmation: token,
            revision: next,
            record_revision: outcome.record_revision,
        },
    );
    let check = || {
        if projects
            .iter()
            .any(|pin| !pin.current(&state, context, outcome.deadline))
        {
            return Err(HostError::Revoked);
        }
        if let (Action::Mount(mount), Some(pin)) = (&args.action, mounted)
            && mount.probe(context, namespace.mode)? != pin
        {
            return Err(HostError::Revoked);
        }
        if let Action::Shared(command) = &args.action
            && command.recipient(context)? != recipient
        {
            return Err(HostError::Revoked);
        }
        // The caller cannot open a source in this locked store again.
        if let (Action::Transfer(command), Some(incoming)) = (&args.action, incoming)
            && incoming.inside
        {
            incoming.require_same(&state, context, command)?;
        }
        recheck()
    };
    match &args.action {
        Action::Custody(_) => {
            let removed = store.rotate(&state, outcome.deadline, check)?;
            report["details"]["previous_key_removed"] = json!(removed);
        }
        Action::Backup(_) => store.install_restored(&state, outcome.deadline, check)?,
        _ => store.commit(&state, outcome.deadline, check)?,
    }
    Ok(report)
}
