//! Local, explicitly confirmed Personal UIA device grants.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_at,
    read_dir_names, same_file_at,
};
use harw_node_listener::DeviceRegistry;
use harw_protocol::{
    device_access::{End, MAX_TERM_SECS, MIN_TERM_SECS, Term},
    uia::{
        ASSISTANT_SESSION_SELECTION, AssistantCapability, AssistantInstanceId,
        AssistantInstanceKey, AssistantInstanceRef, AssistantScope, AssistantSessionRight,
        AssistantSessionScope, CoordinatorRef,
    },
};
use harw_session_host::membership::{UserMembershipResolver as _, VerifiedUserMembership};
use harw_session_host::uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord};
pub(crate) use harw_session_host::uia_grants::permits_personal_cycle as exact_delegate_capabilities;
use harw_session_host::uia_grants::{
    AssistantMembershipGate, HostRights, MAX_TIMED_GRANT, MAX_WORK_STARTS, PersonalUiaGrantState,
    PersonalUiaGrantStore, SessionAccess, UNTIL_REVOKED, WorkStart, review_scopes,
    valid_start_name, valid_starts,
};
use harw_session_host::{AssistantGrantAuthority as _, HostError};
use harw_types::{ContentDigest, DeviceId, NodeId, PermissionTier, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    device_access::{self, permanent_access_current},
    output::Printer,
    personal_uia_lifecycle::retirement::MAX_NAMES,
    personal_uia_provision::{
        INVALID_CONFIRMATION, STORAGE_ERROR, STORE, local_coordinator, lock_current_remote,
        open_private,
    },
    personal_uia_sessions::{Sessions, conversations, transcript_root},
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::{StoreSlot, load_profile},
};

const OWNER_WITHOUT_END: &str =
    "Owner-Geräte behalten ihre Freigabe bis zum Widerruf. Lass --expires-at oder --for weg.";

const DISCOVER: &[AssistantCapability] = &[AssistantCapability::Discover];
const READ_CONVERSATION: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
];
const SEND_MESSAGES: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
];

const DELEGATE_TASKS: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
    AssistantCapability::ObserveActivity,
    AssistantCapability::DelegateTasks,
];
/// A relative end moves between preview and confirmation, so only the absolute
/// one can be confirmed.
const CONFIRM_ABSOLUTE: &str = "Ohne Ablaufzeitpunkt lässt sich diese Freigabe nicht bestätigen. Erstelle die Vorschau erneut ohne --confirm und verwende den dort genannten vollständigen Befehl.";
const DELEGATION_SCOPE: &str =
    "Start vorab freigegebener, rein lesender Intent Cycles (nur für Owner-Geräte mit approve)";
const WORK_RIGHTS_PERMANENT: &str = "Aufträge stoppen, steuern und starten, Rückfragen beantworten sowie Sitzungen dieses Servers ansehen gilt nur bis zum Widerruf und nur für Owner-Geräte mit approve.";
/// Keeps the stored grant below the limit of one row.
const MAX_SESSION_ACCESS_BYTES: usize = 4 * 1024;

#[derive(Clone, Copy)]
enum Action<'a> {
    Grant {
        expires_at: Timestamp,
        capabilities: &'a [AssistantCapability],
    },
    OwnerUntilRevoked {
        capabilities: &'a [AssistantCapability],
        /// Directories for new work. Empty without the right to start any.
        start: &'a [WorkStart],
        /// The right to answer the questions and approvals of the work. No
        /// capability names it.
        answer: bool,
        /// The sight of hosted sessions. No capability names it either.
        sessions: Option<&'a SessionAccess>,
    },
    /// An explicit choice for a device that is not an Owner device. It holds
    /// only together with the stored permanent approval for exactly this role.
    DeviceUntilRevoked {
        capabilities: &'a [AssistantCapability],
        role: PermissionTier,
    },
    Revoke,
}

impl<'a> Action<'a> {
    fn label(self) -> &'static str {
        match self {
            Self::Grant { .. }
            | Self::OwnerUntilRevoked { .. }
            | Self::DeviceUntilRevoked { .. } => "grant",
            Self::Revoke => "revoke",
        }
    }

    fn expiry(self) -> Option<Timestamp> {
        match self {
            Self::Grant { expires_at, .. } => Some(expires_at),
            Self::OwnerUntilRevoked { .. } | Self::DeviceUntilRevoked { .. } => Some(UNTIL_REVOKED),
            Self::Revoke => None,
        }
    }

    fn capabilities(self) -> &'a [AssistantCapability] {
        match self {
            Self::Grant { capabilities, .. }
            | Self::OwnerUntilRevoked { capabilities, .. }
            | Self::DeviceUntilRevoked { capabilities, .. } => capabilities,
            Self::Revoke => &[],
        }
    }

    fn start(self) -> &'a [WorkStart] {
        match self {
            Self::OwnerUntilRevoked { start, .. } => start,
            Self::Grant { .. } | Self::DeviceUntilRevoked { .. } | Self::Revoke => &[],
        }
    }

    fn answer(self) -> bool {
        match self {
            Self::OwnerUntilRevoked { answer, .. } => answer,
            Self::Grant { .. } | Self::DeviceUntilRevoked { .. } | Self::Revoke => false,
        }
    }

    fn sessions(self) -> Option<&'a SessionAccess> {
        match self {
            Self::OwnerUntilRevoked { sessions, .. } => sessions,
            Self::Grant { .. } | Self::DeviceUntilRevoked { .. } | Self::Revoke => None,
        }
    }

    /// Whether this grants a right to stop, to steer or to start work, to
    /// answer what it asks or to see hosted sessions. All of them have the same
    /// publisher and the same requirements.
    fn controls_work(self) -> bool {
        !self.start().is_empty()
            || self.answer()
            || self.sessions().is_some()
            || [
                AssistantCapability::CancelTasks,
                AssistantCapability::SteerTasks,
            ]
            .iter()
            .any(|capability| self.capabilities().contains(capability))
    }

    fn delegation_scope(self) -> Option<&'static str> {
        self.capabilities()
            .contains(&AssistantCapability::DelegateTasks)
            .then_some(DELEGATION_SCOPE)
    }

    fn requires_catalog_review(self) -> bool {
        !matches!(self, Self::Revoke) && (self.capabilities() != DISCOVER || self.controls_work())
    }

    fn check_lifetime(self, now: Timestamp) -> Result<(), HostError> {
        match self {
            Self::Grant { expires_at, .. } => check_expiry(now, expires_at),
            Self::OwnerUntilRevoked { .. } | Self::DeviceUntilRevoked { .. } | Self::Revoke => {
                Ok(())
            }
        }
    }

    /// The role a permanent approval is bound to.
    fn bound_role(self) -> Option<PermissionTier> {
        match self {
            Self::DeviceUntilRevoked { role, .. } => Some(role),
            Self::Grant { .. } | Self::OwnerUntilRevoked { .. } | Self::Revoke => None,
        }
    }
}

/// The end the operator asked for. At most one field is set. Without any an
/// Owner device keeps its rights until revoked, and every other device gets
/// the default duration of its role.
#[derive(Clone, Copy, Default)]
pub(crate) struct RequestedTerm<'a> {
    pub(crate) expires_at: Option<&'a str>,
    /// Whole seconds.
    pub(crate) duration: Option<u32>,
    pub(crate) until_revoked: bool,
}

#[derive(Clone, Copy)]
enum ChosenTerm {
    At(Timestamp),
    For(u32),
    UntilRevoked,
    RoleDefault,
}

impl RequestedTerm<'_> {
    fn choose(self) -> Result<ChosenTerm, String> {
        match (self.expires_at, self.duration, self.until_revoked) {
            (Some(value), None, false) => {
                value.parse::<Timestamp>().map(ChosenTerm::At).map_err(|_| {
                    "Gib einen absoluten RFC-3339-Ablaufzeitpunkt mit Zeitzone an.".into()
                })
            }
            (None, Some(seconds), false) => {
                if !(MIN_TERM_SECS..=MAX_TERM_SECS).contains(&seconds) {
                    return Err("Die Dauer muss zwischen 1 Stunde und 366 Tagen liegen.".into());
                }
                Ok(ChosenTerm::For(seconds))
            }
            (None, None, true) => Ok(ChosenTerm::UntilRevoked),
            (None, None, false) => Ok(ChosenTerm::RoleDefault),
            _ => Err("Wähle entweder --expires-at, --for oder --until-revoked.".into()),
        }
    }
}

/// What the operator asked for, before the role of the device is known.
#[derive(Clone, Copy)]
enum Request<'a> {
    Grant {
        capabilities: &'a [AssistantCapability],
        permissions: GrantPermissions,
        start: &'a [WorkStart],
        sessions: Option<&'a SessionAccess>,
        term: ChosenTerm,
    },
    Revoke,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct GrantPermissions {
    pub(crate) read_conversation: bool,
    pub(crate) send_messages: bool,
    pub(crate) observe_activity: bool,
    pub(crate) delegate_tasks: bool,
    pub(crate) read_persona_revision: bool,
    pub(crate) configure: bool,
    pub(crate) manage_lifecycle: bool,
    pub(crate) manage_devices: bool,
    pub(crate) cancel_tasks: bool,
    /// Also permits to pause and resume.
    pub(crate) steer_tasks: bool,
    /// Answers the questions and approvals of the work. Not a capability.
    pub(crate) answer_approvals: bool,
}

impl GrantPermissions {
    /// The command line options of exactly these rights.
    fn flags(self) -> Vec<&'static str> {
        [
            (self.read_conversation, "--read-conversation"),
            (self.send_messages, "--send-messages"),
            (self.observe_activity, "--observe-activity"),
            (self.delegate_tasks, "--delegate-tasks"),
            (self.read_persona_revision, "--read-persona-revision"),
            (self.configure, "--configure"),
            (self.manage_lifecycle, "--manage-lifecycle"),
            (self.manage_devices, "--allow-manage-devices"),
            (self.cancel_tasks, "--allow-cancel-tasks"),
            (self.steer_tasks, "--allow-steer-tasks"),
            (self.answer_approvals, "--allow-approval-answers"),
        ]
        .into_iter()
        .filter_map(|(chosen, flag)| chosen.then_some(flag))
        .collect()
    }

    fn capabilities(self) -> Result<Vec<AssistantCapability>, String> {
        // Keep the existing order in the confirmation digest. The new read is
        // independent and appears last only when explicitly requested.
        let mut capabilities = self.base_capabilities()?.to_vec();
        if self.read_persona_revision {
            capabilities.push(AssistantCapability::ReadPersonaRevision);
        }
        if self.configure {
            if !self.read_conversation || !self.send_messages {
                return Err(
                    "--configure erfordert --read-conversation und --send-messages.".into(),
                );
            }
            capabilities.push(AssistantCapability::Configure);
        }
        if self.manage_lifecycle {
            capabilities.push(AssistantCapability::ManageLifecycle);
        }
        if self.manage_devices {
            if !self.read_conversation || !self.send_messages {
                return Err(
                    "--allow-manage-devices erfordert --read-conversation und --send-messages."
                        .into(),
                );
            }
            capabilities.push(AssistantCapability::ManageDevices);
        }
        for (chosen, flag, capability) in [
            (
                self.cancel_tasks,
                "--allow-cancel-tasks",
                AssistantCapability::CancelTasks,
            ),
            (
                self.steer_tasks,
                "--allow-steer-tasks",
                AssistantCapability::SteerTasks,
            ),
        ] {
            if chosen {
                self.require_observation(flag)?;
                capabilities.push(capability);
            }
        }
        if self.answer_approvals {
            // The grant keeps this right as its own scope, so nothing is added.
            self.require_observation("--allow-approval-answers")?;
        }
        Ok(capabilities)
    }

    /// A right over work needs the rights to see it.
    fn require_observation(self, flag: &str) -> Result<(), String> {
        if self.read_conversation && self.send_messages && self.observe_activity {
            return Ok(());
        }
        Err(format!(
            "{flag} erfordert --read-conversation, --send-messages und --observe-activity."
        ))
    }

    fn base_capabilities(self) -> Result<&'static [AssistantCapability], String> {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        if self.delegate_tasks {
            if !self.read_conversation || !self.send_messages || !self.observe_activity {
                return Err(
                    "--delegate-tasks erfordert --read-conversation, --send-messages und --observe-activity."
                        .into(),
                );
            }
            return Ok(DELEGATE_TASKS);
        }
        Ok(
            match (
                self.read_conversation,
                self.send_messages,
                self.observe_activity,
            ) {
                (true, true, false) => SEND_MESSAGES,
                (true, false, false) => READ_CONVERSATION,
                (false, false, false) => DISCOVER,
                (true, true, true) => &[Discover, ReadConversation, SendMessage, ObserveActivity],
                (true, false, true) => &[Discover, ReadConversation, ObserveActivity],
                (false, false, true) => &[Discover, ObserveActivity],
                (false, true, _) => {
                    return Err(
                        "Für Senden muss auch der Gesprächsverlauf freigegeben sein.".into(),
                    );
                }
            },
        )
    }
}

/// The directories named by the operator, as the grant stores them. Trust and
/// the project root are checked again when a device starts work.
fn work_starts(directories: &[PathBuf]) -> Result<Vec<WorkStart>, String> {
    if directories.len() > MAX_WORK_STARTS {
        return Err(format!(
            "--allow-start-tasks nimmt höchstens {MAX_WORK_STARTS} Verzeichnisse an."
        ));
    }
    let mut starts = Vec::with_capacity(directories.len());
    for directory in directories {
        let path = std::fs::canonicalize(directory)
            .ok()
            .filter(|path| path.is_dir())
            .ok_or("Ein Verzeichnis für --allow-start-tasks fehlt oder ist nicht lesbar.")?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| valid_start_name(name))
            .ok_or("Der Name eines Verzeichnisses für --allow-start-tasks darf nur aus Buchstaben ohne Umlaute, Ziffern, Bindestrich und Unterstrich bestehen. Er beginnt mit einem Buchstaben oder einer Ziffer und hat höchstens 80 Zeichen.")?
            .to_owned();
        starts.push(WorkStart { name, path });
    }
    if !starts.is_empty() && !valid_starts(&starts) {
        return Err(
            "Die Verzeichnisse für --allow-start-tasks brauchen verschiedene Namen, weil Geräte nur den Namen sehen."
                .into(),
        );
    }
    Ok(starts)
}

/// The chosen sight of hosted sessions, before it is checked.
#[derive(Clone, Copy, Default)]
pub(crate) struct SessionChoice<'a> {
    pub(crate) rights: &'a [AssistantSessionRight],
    pub(crate) selected: &'a [String],
    pub(crate) all: bool,
}

/// The rights which need more than a flag. Both exist only on this machine.
#[derive(Clone, Copy, Default)]
pub(crate) struct LocalRights<'a> {
    pub(crate) start_directories: &'a [PathBuf],
    pub(crate) sessions: SessionChoice<'a>,
}

/// The option values of the rights over sessions, in the stored order.
const SESSION_RIGHTS: [(AssistantSessionRight, &str); 6] = [
    (AssistantSessionRight::ObserveMetadata, "observe"),
    (AssistantSessionRight::ReadHistory, "history"),
    (AssistantSessionRight::Follow, "follow"),
    (AssistantSessionRight::ApprovalNotices, "approval-notices"),
    (AssistantSessionRight::Steer, "steer"),
    (AssistantSessionRight::Cancel, "cancel"),
];

/// The chosen sight of sessions in one canonical order, so that the preview
/// and the confirmation bind the same bytes.
fn session_access(choice: SessionChoice<'_>) -> Result<Option<SessionAccess>, String> {
    let selected = choice.all || !choice.selected.is_empty();
    if choice.rights.is_empty() {
        if selected {
            return Err(
                "--allow-session und --allow-all-sessions erfordern --allow-session-access.".into(),
            );
        }
        return Ok(None);
    }
    if !selected {
        return Err(
            "--allow-session-access erfordert --allow-session ID oder --allow-all-sessions.".into(),
        );
    }
    if choice.all && !choice.selected.is_empty() {
        return Err("Wähle entweder --allow-session oder --allow-all-sessions.".into());
    }
    let acts = |right: &AssistantSessionRight| {
        matches!(
            right,
            AssistantSessionRight::Steer | AssistantSessionRight::Cancel
        )
    };
    if choice.all && choice.rights.iter().any(acts) {
        return Err(
            "steer und cancel erfordern einzeln gewählte Sitzungen mit --allow-session ID.".into(),
        );
    }
    let scope = if choice.all {
        AssistantSessionScope::All {}
    } else {
        let mut sessions = choice
            .selected
            .iter()
            .map(|id| SessionId::try_from_str(id.as_str()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "Eine Sitzungs-ID für --allow-session ist ungültig.")?;
        sessions.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        sessions.dedup();
        if sessions.len() > ASSISTANT_SESSION_SELECTION {
            return Err(format!(
                "--allow-session nimmt höchstens {ASSISTANT_SESSION_SELECTION} Sitzungen an."
            ));
        }
        AssistantSessionScope::Selected { sessions }
    };
    let access = SessionAccess {
        rights: SESSION_RIGHTS
            .into_iter()
            .filter_map(|(right, _)| choice.rights.contains(&right).then_some(right))
            .collect(),
        scope,
    };
    let known = choice
        .rights
        .iter()
        .all(|right| access.rights.contains(right));
    if !known || !access.valid() {
        return Err("Diese Auswahl von Sitzungen kann nicht freigegeben werden.".into());
    }
    let fits =
        serde_json::to_vec(&access).is_ok_and(|bytes| bytes.len() <= MAX_SESSION_ACCESS_BYTES);
    if !fits {
        return Err(
            "Die Auswahl für --allow-session ist zu groß. Wähle weniger Sitzungen oder --allow-all-sessions."
                .into(),
        );
    }
    Ok(Some(access))
}

/// Preview or confirm a grant. An Owner device keeps it until revoked. Any
/// other device gets the chosen end or the default duration of its role. A
/// grant without an absolute end or duration needs the exact instance.
pub(crate) fn grant(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    term: RequestedTerm<'_>,
    permissions: GrantPermissions,
    local: LocalRights<'_>,
    confirm: Option<&str>,
) -> Result<(), String> {
    let capabilities = permissions.capabilities()?;
    if !local.start_directories.is_empty() {
        permissions.require_observation("--allow-start-tasks")?;
    }
    let start = work_starts(local.start_directories)?;
    if !local.sessions.rights.is_empty() {
        permissions.require_observation("--allow-session-access")?;
    }
    let sessions = session_access(local.sessions)?;
    let term = term.choose()?;
    if matches!(term, ChosenTerm::UntilRevoked | ChosenTerm::RoleDefault) && instance.is_none() {
        return Err(
            "Eine Freigabe bis zum Widerruf erfordert die genaue Instanz mit --instance.".into(),
        );
    }
    if matches!(term, ChosenTerm::For(_)) && confirm.is_some() {
        return Err(CONFIRM_ABSOLUTE.into());
    }
    let request = Request::Grant {
        capabilities: &capabilities,
        permissions,
        start: &start,
        sessions: sessions.as_ref(),
        term,
    };
    run(global, device, instance, request, confirm)
}

/// Preview or confirm a revocation against the current exact device binding.
pub(crate) fn revoke(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    confirm: Option<&str>,
) -> Result<(), String> {
    run(global, device, instance, Request::Revoke, confirm)
}

/// Export the current durable reference for one already granted device. The
/// device must still authenticate the coordinator and prove its grant online.
pub(crate) fn export_reference(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    let state = target
        .store
        .administrative_state(&device)
        .map_err(|_| STORAGE_ERROR)?
        .filter(|state| {
            !state.revoked
                && Timestamp::now() < state.expires_at
                && state.node == target.member.node
                && state.key_fingerprint == target.member.key_fingerprint
                && state.membership_revision == target.member.issued_revision
                && state.capabilities.contains(&AssistantCapability::Discover)
                && permanent_access_current(
                    &target.remote_dir,
                    &target.member,
                    &target.record.instance,
                    state.revision,
                    state.expires_at,
                )
                .is_ok()
        })
        .ok_or("Für dieses Gerät ist keine aktuelle UIA-Ansicht freigegeben.")?;
    let records = harw_session_host::record::RecordStore::new(&target.remote_dir.join("host"));
    let epoch = records
        .durable_epoch()
        .map_err(|_| "Die dauerhafte Coordinator-Epoche ist nicht verfügbar.")?;
    target.verify_layout().map_err(|_| STORAGE_ERROR)?;
    if !target
        .registry
        .binding_is_current(&target.member)
        .map_err(|_| STORAGE_ERROR)?
    {
        return Err("Die Mitgliedschaft hat sich während des Exports geändert.".into());
    }
    if target
        .store
        .administrative_state(&device)
        .map_err(|_| STORAGE_ERROR)?
        .as_ref()
        != Some(&state)
    {
        return Err("Die Gerätefreigabe hat sich während des Exports geändert.".into());
    }
    let reference = AssistantInstanceRef {
        key: target.record.instance,
        coordinator: CoordinatorRef {
            node: target.record.coordinator_node,
            key_fingerprint: target.record.coordinator_key,
            epoch,
        },
    };
    reference.validate().map_err(|_| STORAGE_ERROR)?;
    let json = serde_json::to_value(&reference).map_err(|_| STORAGE_ERROR)?;
    let text = serde_json::to_string_pretty(&json).map_err(|_| STORAGE_ERROR)?;
    Printer::new(global.output()).value(&text, json)
}

fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    request: Request<'_>,
    confirm: Option<&str>,
) -> Result<(), String> {
    if confirm.is_some_and(|token| {
        token.len() != 64
            || !token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(INVALID_CONFIRMATION.into());
    }
    if let Request::Grant {
        term: ChosenTerm::At(expires_at),
        ..
    } = request
    {
        check_expiry(Timestamp::now(), expires_at).map_err(|error| error.to_string())?;
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    // Tombstones retain their grants for audit and owner revocation. A
    // pending transfer cannot be used to mint or refresh any authority.
    let target = if matches!(request, Request::Revoke) {
        runtime.block_on(Target::open_for_lifecycle(&home, &device, instance))?
    } else {
        runtime.block_on(Target::open(&home, &device, instance))?
    };
    let action = target.choose_action(request, confirm.is_some())?;
    target.require_own_sessions(action.sessions())?;
    let current = target
        .store
        .administrative_state(&device)
        .map_err(|error| error.to_string())?;
    let expected = current.as_ref().map(|state| state.revision);
    if matches!(action, Action::Revoke) && expected.is_none() {
        return Err("Für dieses Gerät gibt es keine Personal-UIA-Freigabe.".into());
    }
    let token = target.confirmation(action, current.as_ref())?;
    let applied = match confirm {
        Some(confirmed) if confirmed == token.as_str() => Some(
            target
                .publish(action, expected, true)
                .map_err(|error| error.to_string())?,
        ),
        Some(_) => return Err(INVALID_CONFIRMATION.into()),
        None => None,
    };
    let report = Report {
        version: 1,
        state: if applied.is_some() {
            "applied"
        } else {
            "preview"
        },
        action: action.label(),
        profile: &target.profile_name,
        node: target.record.coordinator_node.as_str(),
        instance_id: target.record.instance.instance_id.as_str(),
        device: target.member.device.as_str(),
        membership_revision: target.member.issued_revision,
        expected_grant_revision: expected,
        previous_grant_revoked: current.as_ref().map(|state| state.revoked),
        previous_capabilities: current.as_ref().map(|state| state.capabilities.as_slice()),
        reviewed_catalog: action.requires_catalog_review().then_some(&target.record),
        grant_revision: applied,
        term: GrantTerm::new(action.expiry()),
        capabilities: action.capabilities(),
        work_start: action.start(),
        answer_approvals: action.answer(),
        session_access: action.sessions(),
        delegation_scope: action.delegation_scope(),
        confirmation: confirm.is_none().then_some(token.as_str()),
        role: action.bound_role(),
        confirm_command: match request {
            Request::Grant { permissions, .. } if confirm.is_none() => confirm_command(
                global,
                &device,
                instance,
                permissions,
                action,
                token.as_str(),
            ),
            Request::Grant { .. } | Request::Revoke => None,
        },
    };
    let json = serde_json::to_value(&report)
        .map_err(|_| "Die Gerätefreigabe konnte nicht ausgegeben werden.")?;
    Printer::new(global.output()).value(&report.text(), json)
}

/// One word for a POSIX shell.
fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        value.to_owned()
    } else {
        shell_quoted(value)
    }
}

fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The complete command that confirms exactly this preview, with its absolute
/// end. `None` when a value cannot be shown on one line, never a wrong command.
fn confirm_command(
    global: &GlobalArgs,
    device: &DeviceId,
    instance: Option<&str>,
    permissions: GrantPermissions,
    action: Action<'_>,
    token: &str,
) -> Option<String> {
    let mut words = vec!["harw".to_owned()];
    if let Some(home) = &global.home {
        words.extend(["--home".to_owned(), shell_quoted(home.to_str()?)]);
    }
    if let Some(profile) = &global.profile {
        words.extend(["--profile".to_owned(), shell_quoted(profile)]);
    }
    words.extend(["uia", "grant-personal", "--device"].map(str::to_owned));
    words.push(shell_word(device.as_str()));
    if let Some(instance) = instance {
        words.extend(["--instance".to_owned(), shell_word(instance)]);
    }
    words.extend(permissions.flags().into_iter().map(str::to_owned));
    for entry in action.start() {
        words.extend([
            "--allow-start-tasks".to_owned(),
            shell_quoted(entry.path.to_str()?),
        ]);
    }
    if let Some(access) = action.sessions() {
        let rights: Vec<_> = SESSION_RIGHTS
            .into_iter()
            .filter_map(|(right, name)| access.rights.contains(&right).then_some(name))
            .collect();
        words.extend(["--allow-session-access".to_owned(), rights.join(",")]);
        match &access.scope {
            AssistantSessionScope::All {} => words.push("--allow-all-sessions".to_owned()),
            AssistantSessionScope::Selected { sessions } => {
                for session in sessions {
                    words.extend(["--allow-session".to_owned(), shell_word(session.as_str())]);
                }
            }
        }
    }
    match action {
        Action::Grant { expires_at, .. } => {
            words.extend(["--expires-at".to_owned(), expires_at.to_string()]);
        }
        Action::OwnerUntilRevoked { .. } | Action::DeviceUntilRevoked { .. } => {
            words.push("--until-revoked".to_owned());
        }
        Action::Revoke => return None,
    }
    words.extend(["--confirm".to_owned(), token.to_owned()]);
    let command = words.join(" ");
    (!command.chars().any(char::is_control)).then_some(command)
}

/// Exactly what a review of an assistant access saw. Compared field by field
/// before the effect. It is never evidence of a right.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedGrant {
    pub(crate) instance: AssistantInstanceKey,
    pub(crate) coordinator: NodeId,
    pub(crate) coordinator_key: [u8; 32],
    pub(crate) device: DeviceId,
    pub(crate) node: NodeId,
    pub(crate) key_fingerprint: [u8; 32],
    /// Absent for a device without a membership.
    pub(crate) membership_revision: Option<u64>,
    /// Absent before the first grant.
    pub(crate) grant_revision: Option<NonZeroU64>,
    pub(crate) revoked: bool,
    pub(crate) expires_at: Option<Timestamp>,
    /// The rights of the stored grant, also of an ended or revoked one.
    pub(crate) permissions: Vec<AssistantCapability>,
    pub(crate) settings_scope: Option<ContentDigest>,
    pub(crate) lifecycle_scope: Option<ContentDigest>,
}

impl ReviewedGrant {
    pub(crate) fn new(
        record: &PersonalUiaRecord,
        device: &DeviceId,
        node: &NodeId,
        key_fingerprint: [u8; 32],
        membership_revision: Option<u64>,
        state: Option<&PersonalUiaGrantState>,
    ) -> Result<Self, HostError> {
        let permissions = state.map_or_else(Vec::new, |state| state.capabilities.clone());
        let (settings_scope, lifecycle_scope) = review_scopes(record, &permissions)?;
        Ok(Self {
            instance: record.instance.clone(),
            coordinator: record.coordinator_node.clone(),
            coordinator_key: record.coordinator_key,
            device: device.clone(),
            node: node.clone(),
            key_fingerprint,
            membership_revision,
            grant_revision: state.map(|state| state.revision),
            revoked: state.is_some_and(|state| state.revoked),
            expires_at: state.map(|state| state.expires_at),
            permissions,
            settings_scope,
            lifecycle_scope,
        })
    }
}

/// Read what an approval for this device and assistant would replace.
pub(crate) async fn reviewed_grant(
    home: &Path,
    device: &DeviceId,
    instance: &AssistantInstanceId,
) -> Result<ReviewedGrant, String> {
    Target::open(home, device, Some(instance.as_str()))
        .await?
        .reviewed()
        .map_err(|error| error.to_string())
}

/// Write one approved access while everything the review saw is unchanged. It
/// takes the same path as the local command, but waits for no grant lock.
///
/// # Errors
/// `Busy` after any change since the review. Other refusals follow the local
/// command. No error proves on its own that nothing was written.
pub(crate) async fn apply_reviewed(
    home: &Path,
    reviewed: &ReviewedGrant,
    permissions: &[AssistantCapability],
    end: End,
) -> Result<NonZeroU64, HostError> {
    let capabilities = normalized_permissions(permissions)?;
    let instance = Some(reviewed.instance.instance_id.as_str());
    let target = Target::open(home, &reviewed.device, instance)
        .await
        .map_err(HostError::Busy)?;
    if target.reviewed()? != *reviewed {
        return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
    }
    let capabilities = capabilities.as_slice();
    let action = match (target.current_tier()?, end) {
        (PermissionTier::Owner, End::At(_)) => {
            return Err(HostError::Denied(OWNER_WITHOUT_END.into()));
        }
        (PermissionTier::Owner, End::UntilRevoked) => Action::OwnerUntilRevoked {
            capabilities,
            start: &[],
            // A remote access review never shows these two rights.
            answer: false,
            sessions: None,
        },
        (_, End::At(unix)) => Action::Grant {
            expires_at: Timestamp::from_second(unix)
                .map_err(|_| HostError::Denied("Der Ablaufzeitpunkt ist ungültig.".into()))?,
            capabilities,
        },
        (role, End::UntilRevoked) => Action::DeviceUntilRevoked { capabilities, role },
    };
    target.publish(action, reviewed.grant_revision, false)
}

/// End one stored access while everything the question showed is unchanged. It
/// also works for an assistant that is no longer hosted here.
///
/// # Errors
/// `Busy` before any write, with `device_access::CHANGED` after a change. No
/// other error proves that nothing was written.
pub(crate) async fn revoke_reviewed(
    home: &Path,
    reviewed: &ReviewedGrant,
) -> Result<NonZeroU64, HostError> {
    let instance = Some(reviewed.instance.instance_id.as_str());
    let target = Target::open_for_lifecycle(home, &reviewed.device, instance)
        .await
        .map_err(HostError::Busy)?;
    let current = target
        .reviewed()
        .map_err(|_| HostError::Busy("the stored access cannot be read completely".into()))?;
    if reviewed.revoked || current != *reviewed {
        return Err(HostError::Busy(device_access::CHANGED.into()));
    }
    target.publish(Action::Revoke, reviewed.grant_revision, true)
}

/// The rights in the order the grant store keeps them. Refuses a combination
/// the local command cannot express, and the management of devices and the
/// rights over work, which are granted only on the gateway's own machine.
pub(crate) fn normalized_permissions(
    permissions: &[AssistantCapability],
) -> Result<Vec<AssistantCapability>, HostError> {
    let has = |capability| permissions.contains(&capability);
    let capabilities = GrantPermissions {
        read_conversation: has(AssistantCapability::ReadConversation),
        send_messages: has(AssistantCapability::SendMessage),
        observe_activity: has(AssistantCapability::ObserveActivity),
        delegate_tasks: has(AssistantCapability::DelegateTasks),
        read_persona_revision: has(AssistantCapability::ReadPersonaRevision),
        configure: has(AssistantCapability::Configure),
        manage_lifecycle: has(AssistantCapability::ManageLifecycle),
        manage_devices: false,
        cancel_tasks: false,
        steer_tasks: false,
        answer_approvals: false,
    }
    .capabilities()
    .map_err(HostError::Denied)?;
    if capabilities.len() != permissions.len() || !capabilities.iter().all(|cap| has(*cap)) {
        return Err(HostError::Denied(
            "Diese Kombination von Rechten kann hier nicht freigegeben werden.".into(),
        ));
    }
    Ok(capabilities)
}

pub(crate) struct Target {
    home: PathBuf,
    custody_home: Option<PathBuf>,
    profile_name: String,
    remote_dir: PathBuf,
    remote: File,
    state: File,
    instance_state: File,
    instance_dir: PathBuf,
    slot: StoreSlot,
    explicit_instance: bool,
    grants: File,
    record: PersonalUiaRecord,
    registry: Arc<Registry>,
    member: VerifiedUserMembership,
    store: PersonalUiaGrantStore,
}

impl Target {
    pub(crate) async fn open(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
    ) -> Result<Self, String> {
        Self::open_reviewed(home, device, requested, |_, _| Ok(())).await
    }

    /// Validate the exact resolved listener and AuthHub destination just
    /// before the public-key lookup. The check cannot supply a replacement.
    pub(crate) async fn open_reviewed(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
        check: impl FnOnce(&str, &harw_config::ResolvedConfig) -> Result<(), String>,
    ) -> Result<Self, String> {
        let mut target = Self::open_checked(home, device, requested, check).await?;
        if !crate::personal_uia_lifecycle::hosted_here(home, target.record()) {
            return Err("Diese Personal UIA ist an diesem Gateway nicht mehr aktiv.".into());
        }
        if let Some(minimum) = target.record.lifecycle.minimum_epoch {
            let records =
                harw_session_host::record::RecordStore::new(&target.remote_dir.join("host"));
            if records.durable_epoch().map_err(|error| error.to_string())? < minimum {
                return Err(
                    "Die gespeicherte Host-Epoche liegt vor der Übernahme dieser UIA.".into(),
                );
            }
        }
        // A team operation can also read a migrated second instance.
        // Keep the host identity source even when the first is still local.
        target.custody_home = Some(home.to_path_buf());
        Ok(target)
    }

    /// Lifecycle administration and grant revocation may open a slot that
    /// is no longer actively hosted on this machine.
    pub(crate) async fn open_for_lifecycle(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
    ) -> Result<Self, String> {
        Self::open_checked(home, device, requested, |_, _| Ok(())).await
    }

    async fn open_checked(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
        check: impl FnOnce(&str, &harw_config::ResolvedConfig) -> Result<(), String>,
    ) -> Result<Self, String> {
        let profile_name = harw_home::active_profile_name(home);
        let profile = harw_home::profile_dir(home, &profile_name)
            .map_err(|_| "Aktives Profil nicht verfügbar.")?;
        let remote_dir = profile.join(STATE_DIR_NAME).join("remote");
        let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
        let registry = Arc::new(Registry::open(remote_dir.clone())?);
        let member = registry.owner_provisioning_membership(device)?;
        let host_config = harw_config::discover_config(&[home.to_path_buf(), profile])
            .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
        check(&profile_name, &host_config)?;
        let coordinator = local_coordinator(&host_config).await?;
        let instance = requested
            .map(AssistantInstanceId::parse)
            .transpose()
            .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
        Self::open_known(
            home,
            profile_name,
            remote_dir,
            remote,
            registry,
            member,
            coordinator,
            instance,
        )
    }

    /// For a visit inside the gateway, which already proved its own
    /// coordinator key. It asks no AuthHub and only reads.
    pub(crate) fn open_mounted(
        home: &Path,
        device: &DeviceId,
        instance: &AssistantInstanceRef,
    ) -> Result<Self, String> {
        let profile_name = harw_home::active_profile_name(home);
        let remote_dir = harw_home::profile_dir(home, &profile_name)
            .map_err(|_| "Aktives Profil nicht verfügbar.")?
            .join(STATE_DIR_NAME)
            .join("remote");
        let remote = open_private(&remote_dir).map_err(|_| STORAGE_ERROR)?;
        let registry = Arc::new(Registry::open(remote_dir.clone())?);
        let member = registry.owner_provisioning_membership(device)?;
        let target = Self::open_known(
            home,
            profile_name,
            remote_dir,
            remote,
            registry,
            member,
            (
                instance.coordinator.node.clone(),
                instance.coordinator.key_fingerprint,
            ),
            Some(instance.key.instance_id.clone()),
        )?;
        if target.record.instance != instance.key {
            return Err(STORAGE_ERROR.into());
        }
        Ok(target)
    }

    #[allow(clippy::too_many_arguments)] // Both callers opened exactly these parts.
    fn open_known(
        home: &Path,
        profile_name: String,
        remote_dir: PathBuf,
        remote: File,
        registry: Arc<Registry>,
        member: VerifiedUserMembership,
        (node, fingerprint): (NodeId, [u8; 32]),
        instance: Option<AssistantInstanceId>,
    ) -> Result<Self, String> {
        let owner = AssistantScope {
            issuer: node.clone(),
            issuer_key_fingerprint: fingerprint,
            tenant: member.tenant.clone(),
            user_id: member.user_id.clone(),
        };
        let index = load_profile(&remote).map_err(|_| STORAGE_ERROR)?;
        let (key, slot) = index
            .select(&owner, instance.as_ref())
            .map_err(|error| match error {
                HostError::NotFound => {
                    "Keine passende Personal UIA für die exakte Mitgliedschaft.".to_owned()
                }
                other => other.to_string(),
            })?;
        let state = open_child(&remote, STORE).map_err(|_| STORAGE_ERROR)?;
        let instance_state = slot.open_root(&state, key).map_err(|_| STORAGE_ERROR)?;
        let instance_dir = remote_dir
            .join(STORE)
            .join(slot.relative_root(key).map_err(|_| STORAGE_ERROR)?);
        let catalog = PersonalUiaCatalog::from_directory(
            open_child(&state, "catalog").map_err(|_| STORAGE_ERROR)?,
        )
        .map_err(|_| STORAGE_ERROR)?;
        let record = catalog
            .read(key)
            .map_err(|_| STORAGE_ERROR)?
            .ok_or("Personal-UIA-Katalogeintrag fehlt.")?;
        if record.coordinator_node != node || record.coordinator_key != fingerprint {
            return Err(
                "Der lokale Coordinator stimmt mit dem Personal-UIA-Katalog nicht überein.".into(),
            );
        }
        let grants = open_child(&instance_state, "grants").map_err(|_| STORAGE_ERROR)?;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            grants.try_clone().map_err(|_| STORAGE_ERROR)?,
            key.clone(),
            node,
            fingerprint,
            registry.clone(),
        )
        .map_err(|_| STORAGE_ERROR)?
        .with_floor(open_child(&state, "catalog").map_err(|_| STORAGE_ERROR)?)
        .map_err(|_| STORAGE_ERROR)?;
        let target = Self {
            home: home.to_path_buf(),
            custody_home: None,
            profile_name,
            remote_dir,
            remote,
            state,
            instance_state,
            instance_dir,
            slot,
            explicit_instance: instance.is_some(),
            grants,
            record,
            registry,
            member,
            store,
        };
        target.verify_layout().map_err(|error| error.to_string())?;
        Ok(target)
    }

    /// The Harw home this target was opened from.
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn profile_name(&self) -> &str {
        &self.profile_name
    }

    pub(crate) fn remote_dir(&self) -> &Path {
        &self.remote_dir
    }

    pub(crate) fn instance_dir(&self) -> PathBuf {
        self.instance_dir.clone()
    }

    pub(crate) fn member(&self) -> &VerifiedUserMembership {
        &self.member
    }

    pub(crate) fn record(&self) -> &PersonalUiaRecord {
        &self.record
    }

    /// Every stored device grant of this assistant, also of devices which are
    /// no longer enrolled. This takes no lock and changes nothing. One row that
    /// cannot be read fails the whole listing.
    pub(crate) fn device_grants(
        &self,
    ) -> Result<Vec<(DeviceId, PersonalUiaGrantState)>, HostError> {
        stored_grants(&self.grants, &self.store)
    }

    /// Withdraw every device grant that is not revoked yet. The caller holds
    /// the catalog of [`Self::with_current_catalog`] through the whole call.
    pub(crate) fn withdraw_device_grants(&self) -> Result<(), HostError> {
        withdraw_grants(&self.grants, &self.store)
    }

    pub(crate) fn directory_identity(&self) -> io::Result<(u64, u64)> {
        directory_identity(&self.remote)
    }

    /// Execute against the exact published owner, definition and config revision
    /// while the roster and its device/pin policy are held stable.
    pub(crate) fn with_current_catalog<T>(
        &self,
        operation: impl FnOnce(&PersonalUiaCatalog, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_catalog(
            |current| {
                if *current == self.record {
                    Ok(())
                } else {
                    Err(HostError::Busy(INVALID_CONFIRMATION.into()))
                }
            },
            operation,
        )
    }

    /// Like [`Self::with_current_catalog`], but the owner may have changed the
    /// configuration since this target was opened. The operation gets the live
    /// record. Only for work that was already admitted, never for a new effect.
    pub(crate) fn with_continued_catalog<T>(
        &self,
        operation: impl FnOnce(&PersonalUiaCatalog, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_catalog(
            |current| {
                if continues(&self.record, current) {
                    Ok(())
                } else {
                    Err(HostError::Revoked)
                }
            },
            operation,
        )
    }

    fn with_catalog<T>(
        &self,
        accepts: impl Fn(&PersonalUiaRecord) -> Result<(), HostError>,
        operation: impl FnOnce(&PersonalUiaCatalog, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let _policy =
            lock_current_remote(&self.remote_dir, &self.remote).map_err(HostError::Storage)?;
        let catalog = self.verify_layout()?;
        let mut operation = Some(operation);
        let mut result = None;
        self.registry.with_current_member(&self.member, &mut || {
            let current = catalog
                .read(&self.record.instance)?
                .ok_or(HostError::Revoked)?;
            accepts(&current)?;
            let operation = operation.take().ok_or(HostError::Revoked)?;
            result = Some(operation(&catalog, &current)?);
            Ok(())
        })?;
        result.ok_or(HostError::Revoked)
    }

    pub(crate) fn with_current_work_directory<T>(
        &self,
        operation: impl FnOnce(&File, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_current_catalog(|catalog, record| {
            catalog.with_exact_records(&[record], || operation(&self.instance_state, record))
        })
    }

    /// Like [`Self::with_current_work_directory`] on the live record of
    /// [`Self::with_continued_catalog`]. Only for work that was already
    /// admitted, never for a new effect.
    pub(crate) fn with_continued_work_directory<T>(
        &self,
        operation: impl FnOnce(&File, &PersonalUiaRecord) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_continued_catalog(|catalog, record| {
            catalog.with_exact_records(&[record], || operation(&self.instance_state, record))
        })
    }

    /// Gate for a new job inside a commit which already holds the catalog lock
    /// on this exact record, also when the host took that lock. It takes no
    /// lock itself and refuses an unreadable state.
    pub(crate) fn require_new_work(&self) -> Result<(), HostError> {
        let catalog = PersonalUiaCatalog::from_directory(open_child(&self.state, "catalog")?)?;
        if catalog.read(&self.record.instance)?.as_ref() != Some(&self.record) {
            return Err(HostError::Revoked);
        }
        catalog.require_new_work(&self.record)
    }

    /// Verify the local profile and pinned instance while holding the current
    /// membership, coordinator epoch and catalog in their normal order.
    pub(crate) fn with_current_work_directory_at_live_epoch<T>(
        &self,
        operation: impl FnOnce(
            &File,
            &PersonalUiaCatalog,
            &PersonalUiaRecord,
            NonZeroU64,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_current_catalog(|catalog, record| {
            let records =
                harw_session_host::record::RecordStore::new(&self.remote_dir.join("host"));
            let epoch = records.durable_epoch()?;
            records
                .with_stable_epoch(epoch.get(), || {
                    catalog.with_exact_records(&[record], || {
                        operation(&self.instance_state, catalog, record, epoch)
                    })
                })
                .ok_or(HostError::Revoked)?
        })
    }

    pub(crate) fn with_current_team_pair<T>(
        &self,
        recipient: &Self,
        operation: impl FnOnce(
            &PersonalUiaCatalog,
            &PersonalUiaRecord,
            &PersonalUiaRecord,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if self.remote_dir != recipient.remote_dir
            || self.directory_identity()? != recipient.directory_identity()?
            || self.member != recipient.member
            || self.record.instance.scope != recipient.record.instance.scope
            || self.record.instance == recipient.record.instance
        {
            return Err(HostError::Revoked);
        }
        self.with_current_catalog(|catalog, origin| {
            recipient.verify_layout()?;
            let target = &recipient.record;
            operation(catalog, origin, target)
        })
    }

    /// A grant until revocation needs an Owner device or the stored permanent
    /// approval of this exact revision. Timed grants pass.
    fn require_permanent_access(
        &self,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> Result<(), HostError> {
        permanent_access_current(
            &self.remote_dir,
            &self.member,
            &self.record.instance,
            revision,
            expires_at,
        )
    }

    /// Sample the exact device's current send grant while the caller holds
    /// the enrollment and membership policy from an ordered Target callback.
    pub(crate) fn current_send_grant(&self) -> Result<PersonalUiaGrantState, HostError> {
        self.require_current_custody()?;
        self.record.require_active()?;
        let grant = self
            .store
            .administrative_state(&self.member.device)?
            .filter(|grant| {
                !grant.revoked
                    && Timestamp::now() < grant.expires_at
                    && grant.node == self.member.node
                    && grant.key_fingerprint == self.member.key_fingerprint
                    && grant.membership_revision == self.member.issued_revision
                    && grant
                        .capabilities
                        .contains(&AssistantCapability::ReadConversation)
                    && grant
                        .capabilities
                        .contains(&AssistantCapability::SendMessage)
            })
            .ok_or(HostError::Revoked)?;
        self.require_permanent_access(grant.revision, grant.expires_at)?;
        Ok(grant)
    }

    /// Refuse a device whose grant was withdrawn. Work of the local terminal
    /// needs no grant, so a missing one says nothing. The caller holds the same
    /// policy as for [`Self::current_send_grant`].
    pub(crate) fn require_no_withdrawn_grant(&self) -> Result<(), HostError> {
        match self.store.administrative_state(&self.member.device)? {
            Some(grant) if grant.revoked => Err(HostError::Revoked),
            _ => Ok(()),
        }
    }

    /// Sample the exact grant inside an ordered Target callback, before the
    /// short commit that independently checks its revision and expiry.
    pub(crate) fn current_delegate_grant(&self) -> Result<PersonalUiaGrantState, HostError> {
        if !self.registry.binding_is_current(&self.member)? {
            return Err(HostError::Revoked);
        }
        require_delegate_owner(&self.remote_dir, &self.member)?;
        let grant = self.current_send_grant()?;
        if !exact_delegate_capabilities(&grant.capabilities) {
            return Err(HostError::Revoked);
        }
        Ok(grant)
    }

    /// Called within the current owner membership and catalog operation.
    pub(crate) fn with_current_recall_grant<T>(
        &self,
        grant: &PersonalUiaGrantState,
        publish: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.require_permanent_access(grant.revision, grant.expires_at)?;
        self.store.with_current_maintenance_recall_grant(
            &self.member,
            grant.revision,
            grant.expires_at,
            publish,
        )
    }

    fn store_at_epoch(
        &self,
        epoch: NonZeroU64,
    ) -> Result<(AssistantInstanceRef, PersonalUiaGrantStore), HostError> {
        self.require_current_custody()?;
        if !self.record.lifecycle.visible_at(epoch) {
            return Err(HostError::Revoked);
        }
        let instance = AssistantInstanceRef {
            key: self.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: self.record.coordinator_node.clone(),
                key_fingerprint: self.record.coordinator_key,
                epoch,
            },
        };
        let store = PersonalUiaGrantStore::from_directory(
            self.grants.try_clone()?,
            instance.clone(),
            self.registry.clone(),
        )?
        .with_floor(open_child(&self.state, "catalog")?)?;
        Ok((instance, store))
    }

    /// The separate hosted-chat scope of this exact live device grant. A
    /// conversation grant by itself never authorizes reading other sessions.
    pub(crate) fn memory_session_access(
        &self,
        epoch: NonZeroU64,
        grant: &PersonalUiaGrantState,
    ) -> Result<Option<harw_session_host::uia_grants::SessionAccess>, HostError> {
        let (_, store) = self.store_at_epoch(epoch)?;
        store.session_access(&self.member, grant.revision, grant.expires_at, &self.record)
    }

    /// Hold the exact read/send grant while admitting one short local work effect.
    /// The caller retains independent owner, epoch and catalog authority.
    pub(crate) fn with_current_work_grant<T>(
        &self,
        epoch: NonZeroU64,
        revision: NonZeroU64,
        expires_at: Timestamp,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_current_effect_grant(
            epoch,
            revision,
            expires_at,
            AssistantCapability::SendMessage,
            effect,
        )
    }

    /// Called under the Target's policy, membership, epoch and catalog guards.
    /// Keep the exact delegation grant locked through one admission.
    pub(crate) fn with_current_delegate_grant<T>(
        &self,
        epoch: NonZeroU64,
        revision: NonZeroU64,
        expires_at: Timestamp,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        require_delegate_owner(&self.remote_dir, &self.member)?;
        self.with_current_effect_grant(
            epoch,
            revision,
            expires_at,
            AssistantCapability::DelegateTasks,
            effect,
        )
    }

    fn with_current_effect_grant<T>(
        &self,
        epoch: NonZeroU64,
        revision: NonZeroU64,
        expires_at: Timestamp,
        capability: AssistantCapability,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.require_permanent_access(revision, expires_at)?;
        self.record.require_active()?;
        let (instance, store) = self.store_at_epoch(epoch)?;
        let mut effect = Some(effect);
        let mut output = None;
        store.with_current_delivery(
            &instance,
            &self.member,
            revision,
            expires_at,
            capability,
            &mut || {
                self.require_current_custody()?;
                output = Some(effect.take().ok_or(HostError::Revoked)?()?);
                Ok(())
            },
        )?;
        output.ok_or(HostError::Revoked)
    }

    /// Keep a previously selected activity grant stable through one short
    /// effect. Do not silently substitute a newer grant on the same device.
    pub(crate) fn with_exact_activity_grant<T>(
        &self,
        epoch: NonZeroU64,
        grant: &PersonalUiaGrantState,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.with_current_effect_grant(
            epoch,
            grant.revision,
            grant.expires_at,
            AssistantCapability::ObserveActivity,
            effect,
        )
    }

    /// Read a bounded set of known jobs under the live activity grant.
    /// The caller already holds membership, catalog and coordinator guards.
    pub(crate) fn with_current_activity_grant<T>(
        &self,
        epoch: NonZeroU64,
        read: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let grant = self
            .store
            .administrative_state(&self.member.device)?
            .ok_or(HostError::Revoked)?;
        self.require_permanent_access(grant.revision, grant.expires_at)?;
        let (instance, store) = self.store_at_epoch(epoch)?;
        let mut read = Some(read);
        let mut output = None;
        store.with_current_delivery(
            &instance,
            &self.member,
            grant.revision,
            grant.expires_at,
            AssistantCapability::ObserveActivity,
            &mut || {
                let snapshot = read.take().ok_or(HostError::Revoked)?()?;
                if Timestamp::now() >= grant.expires_at {
                    return Err(HostError::Revoked);
                }
                output = Some(snapshot);
                Ok(())
            },
        )?;
        output.ok_or(HostError::Revoked)
    }

    #[cfg(test)]
    pub(crate) fn apply_fixture_grant(
        &self,
        expires_at: Timestamp,
        capabilities: &'static [AssistantCapability],
    ) -> Result<NonZeroU64, HostError> {
        self.apply(
            Action::Grant {
                expires_at,
                capabilities,
            },
            None,
        )
    }

    fn current_tier(&self) -> Result<PermissionTier, HostError> {
        self.with_current_catalog(|_, _| {
            active_device(&self.remote_dir, &self.member).map(|row| row.tier)
        })
    }

    /// The stored state as a review compares it.
    fn reviewed(&self) -> Result<ReviewedGrant, HostError> {
        let state = self.store.administrative_state(&self.member.device)?;
        ReviewedGrant::new(
            &self.record,
            &self.member.device,
            &self.member.node,
            self.member.key_fingerprint,
            Some(self.member.issued_revision),
            state.as_ref(),
        )
    }

    /// Turn the request into one exact change once the role of the device is
    /// known. The rights of an Owner device have no end but a revocation.
    fn choose_action<'a>(
        &self,
        request: Request<'a>,
        confirmed: bool,
    ) -> Result<Action<'a>, String> {
        let Request::Grant {
            capabilities,
            permissions,
            start,
            sessions,
            term,
        } = request
        else {
            return Ok(Action::Revoke);
        };
        let tier = self.current_tier().map_err(|error| error.to_string())?;
        let default = match (term, tier) {
            (ChosenTerm::RoleDefault, role) if role != PermissionTier::Owner => {
                Some(device_access::default_term(&self.remote_dir, role).map_err(|_| {
                    "Die Standarddauer dieser Rolle ist nicht lesbar. Gib --expires-at, --for oder --until-revoked an."
                })?)
            }
            _ => None,
        };
        chosen_action(
            Timestamp::now(),
            capabilities,
            HostRights {
                start,
                answer: permissions.answer_approvals,
                sessions,
            },
            term,
            tier,
            default,
            confirmed,
        )
    }

    /// Every selected session must be one of this owner and hosted here right
    /// now. A missing session and one of somebody else look the same.
    fn require_own_sessions(&self, access: Option<&SessionAccess>) -> Result<(), String> {
        let Some(SessionAccess {
            scope: AssistantSessionScope::Selected { sessions },
            ..
        }) = access
        else {
            return Ok(());
        };
        let unreadable = |_| "Die Sitzungen dieses Servers sind gerade nicht lesbar.".to_owned();
        let catalog = self.verify_layout().map_err(unreadable)?;
        let transcripts = transcript_root(&self.home, &self.remote_dir).map_err(unreadable)?;
        let hosted = Sessions {
            records: harw_session_host::record::RecordStore::new(&self.remote_dir.join("host")),
            transcripts: &transcripts,
            epoch: None,
            tenant: &self.member.tenant,
            own: conversations(&self.remote, &catalog).map_err(unreadable)?,
        };
        for session in sessions {
            if hosted.find(session).map_err(unreadable)?.is_none() {
                return Err(
                    "Eine Sitzung für --allow-session gehört nicht zu den eigenen Sitzungen dieses Servers."
                        .into(),
                );
            }
        }
        Ok(())
    }

    /// Publish one reviewed change together with its permanent approval.
    ///
    /// For a device without the Owner role the approval of the next revision
    /// is stored first, so that a crash leaves at most an approval without a
    /// grant. That one is harmless, because it names a revision and a role. An
    /// Owner grant removes older approvals before it is written. Otherwise it
    /// could wake up with its wider rights after a downgrade.
    ///
    /// The list is never written under the policy or grant locks of
    /// [`Self::apply_with`]. Without `wait` a busy grant slot is refused.
    fn publish(
        &self,
        action: Action<'_>,
        expected: Option<NonZeroU64>,
        wait: bool,
    ) -> Result<NonZeroU64, HostError> {
        let instance = &self.record.instance;
        let forget = |keep| {
            device_access::forget_permanent(&self.remote_dir, &self.member.device, instance, keep)
        };
        match action {
            Action::DeviceUntilRevoked { role, .. } => {
                device_access::approve_permanent(
                    &self.remote_dir,
                    self.permanent_approval(role, expected)?,
                )?;
            }
            Action::OwnerUntilRevoked { .. } => forget(None)?,
            Action::Grant { .. } | Action::Revoke => {}
        }
        let revision = self.apply_with(action, expected, wait)?;
        // The new revision already ends every other approval.
        if forget(action.bound_role().map(|_| revision)).is_err() {
            tracing::warn!("an outdated permanent device approval could not be removed");
        }
        Ok(revision)
    }

    fn permanent_approval(
        &self,
        role: PermissionTier,
        expected: Option<NonZeroU64>,
    ) -> Result<device_access::Permanent, HostError> {
        let grant_revision = match expected {
            Some(revision) => revision
                .checked_add(1)
                .ok_or_else(|| HostError::Busy(INVALID_CONFIRMATION.into()))?,
            None => NonZeroU64::MIN,
        };
        Ok(device_access::Permanent {
            device: self.member.device.clone(),
            key_fingerprint: self.member.key_fingerprint,
            instance: self.record.instance.clone(),
            role,
            grant_revision,
        })
    }

    // Called with the remote device policy locked for both preview and commit.
    fn check_owner_policy(&self, action: Action<'_>) -> Result<(), HostError> {
        let lifecycle_only = action.capabilities()
            == [
                AssistantCapability::Discover,
                AssistantCapability::ManageLifecycle,
            ];
        if !matches!(action, Action::Revoke) && !lifecycle_only {
            self.record.require_active()?;
        }
        if matches!(action, Action::OwnerUntilRevoked { .. }) {
            if !self.explicit_instance {
                return Err(HostError::Revoked);
            }
            if active_device(&self.remote_dir, &self.member)?.tier != PermissionTier::Owner {
                return Err(HostError::Denied(
                    "Diese Freigabe bis zum Widerruf erfordert ein aktives Owner-Gerät. Seine Rolle hat sich geändert. Erstelle eine neue Vorschau."
                        .into(),
                ));
            }
        }
        if let Action::DeviceUntilRevoked { role, .. } = action {
            if !self.explicit_instance {
                return Err(HostError::Revoked);
            }
            if role == PermissionTier::Owner
                || active_device(&self.remote_dir, &self.member)?.tier != role
            {
                return Err(HostError::Denied(
                    "Die Rolle des Geräts hat sich seit der Prüfung geändert. Erstelle eine neue Vorschau."
                        .into(),
                ));
            }
        }
        // The lifetime never replaces the requirements of a single right.
        if action
            .capabilities()
            .contains(&AssistantCapability::ManageLifecycle)
        {
            if !self.explicit_instance {
                return Err(HostError::Revoked);
            }
            require_delegate_owner(&self.remote_dir, &self.member)?;
        }
        if action.delegation_scope().is_some() {
            if !exact_delegate_capabilities(action.capabilities()) {
                return Err(HostError::Revoked);
            }
            require_delegate_owner(&self.remote_dir, &self.member)?;
        }
        if action
            .capabilities()
            .contains(&AssistantCapability::Configure)
        {
            if !self.explicit_instance || !self.record.is_active() {
                return Err(HostError::Revoked);
            }
            require_delegate_owner(&self.remote_dir, &self.member)?;
        }
        if action
            .capabilities()
            .contains(&AssistantCapability::ManageDevices)
        {
            if !self.explicit_instance || !self.record.is_active() {
                return Err(HostError::Revoked);
            }
            if !matches!(action, Action::OwnerUntilRevoked { .. }) {
                return Err(HostError::Denied(
                    "Die Geräteverwaltung gilt nur bis zum Widerruf und nur für Owner-Geräte."
                        .into(),
                ));
            }
            require_delegate_owner(&self.remote_dir, &self.member)?;
        }
        if action.controls_work() {
            if !self.explicit_instance || !self.record.is_active() {
                return Err(HostError::Revoked);
            }
            if !matches!(action, Action::OwnerUntilRevoked { .. }) {
                return Err(HostError::Denied(WORK_RIGHTS_PERMANENT.into()));
            }
            require_delegate_owner(&self.remote_dir, &self.member)?;
        }
        Ok(())
    }

    fn confirmation(
        &self,
        action: Action<'_>,
        current: Option<&PersonalUiaGrantState>,
    ) -> Result<String, String> {
        if !matches!(action, Action::Revoke) {
            self.with_current_catalog(|_, _| self.check_owner_policy(action))
                .map_err(|error| error.to_string())?;
        }
        let remote = directory_identity(&self.remote).map_err(|_| STORAGE_ERROR)?;
        let grants = directory_identity(&self.grants).map_err(|_| STORAGE_ERROR)?;
        let exact = serde_json::to_vec(&(
            "harw.personal-uia.presentation-grant/v1",
            &self.profile_name,
            remote,
            grants,
            action.label(),
            action.expiry(),
            action.capabilities(),
            &self.member.device,
            &self.member.node,
            self.member.key_fingerprint,
            self.member.issued_revision,
            &self.record.instance,
            &self.record.coordinator_node,
            self.record.coordinator_key,
            &self.record.canonical_session,
            current,
        ))
        .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
        let exact = bind_start(exact, action.start())?;
        let exact = bind_answer(exact, action.answer())?;
        let exact = bind_sessions(exact, action.sessions())?;
        review_token(&exact, action, &self.record).map(|token| token.to_string())
    }

    // A long-lived maintenance target may outlive local receiver custody.
    // Always check the configured host again before an authorized effect.
    fn require_current_custody(&self) -> Result<(), HostError> {
        let Some(home) = &self.custody_home else {
            return Ok(());
        };
        if !crate::personal_uia_lifecycle::hosted_here(home, &self.record) {
            return Err(HostError::Revoked);
        }
        if let Some(floor) = self.record.lifecycle.minimum_epoch {
            let records =
                harw_session_host::record::RecordStore::new(&self.remote_dir.join("host"));
            if records.durable_epoch()? < floor {
                return Err(HostError::Revoked);
            }
        }
        Ok(())
    }

    fn verify_layout(&self) -> Result<PersonalUiaCatalog, HostError> {
        self.require_current_custody()?;
        let key = &self.record.instance;
        let configured = load_profile(&self.remote)?;
        let requested = self.explicit_instance.then_some(&key.instance_id);
        let (current_key, current_slot) = configured.select(&key.scope, requested)?;
        if current_key != key || current_slot != self.slot {
            return Err(HostError::Revoked);
        }
        let current_state = open_child(&self.remote, STORE)?;
        let current_instance_state = self.slot.open_root(&current_state, key)?;
        let current_grants = open_child(&current_instance_state, "grants")?;
        if directory_identity(&current_state)? != directory_identity(&self.state)?
            || directory_identity(&current_instance_state)?
                != directory_identity(&self.instance_state)?
            || directory_identity(&current_grants)? != directory_identity(&self.grants)?
        {
            return Err(HostError::Revoked);
        }
        let catalog = PersonalUiaCatalog::from_directory(open_child(&current_state, "catalog")?)?;
        if let Some(home) = self.custody_home.clone() {
            catalog.install_custody_guard(move |row| {
                crate::personal_uia_lifecycle::hosted_here(&home, row)
            })?;
        }
        let current = catalog
            .read(&self.record.instance)?
            .ok_or(HostError::Revoked)?;
        if current.coordinator_node != self.record.coordinator_node
            || current.coordinator_key != self.record.coordinator_key
            || current.canonical_session != self.record.canonical_session
        {
            return Err(HostError::Revoked);
        }
        Ok(catalog)
    }

    #[cfg(test)]
    fn apply(
        &self,
        action: Action<'_>,
        expected: Option<NonZeroU64>,
    ) -> Result<NonZeroU64, HostError> {
        self.apply_with(action, expected, true)
    }

    /// Write one change under the policy, epoch, catalog and grant locks. Only
    /// a revocation and a selection grant can wait for the grant lock, the
    /// latter not without `wait`.
    fn apply_with(
        &self,
        action: Action<'_>,
        expected: Option<NonZeroU64>,
        wait: bool,
    ) -> Result<NonZeroU64, HostError> {
        let _policy =
            lock_current_remote(&self.remote_dir, &self.remote).map_err(HostError::Storage)?;
        let catalog = self.verify_layout()?;
        match action {
            Action::Grant { .. }
            | Action::OwnerUntilRevoked { .. }
            | Action::DeviceUntilRevoked { .. } => {
                let capabilities = action.capabilities();
                let expires_at = action.expiry().ok_or(HostError::Revoked)?;
                action.check_lifetime(Timestamp::now())?;
                self.check_owner_policy(action)?;
                if let Some(role) = action.bound_role()
                    && !device_access::permanent_approved(
                        &self.remote_dir,
                        &self.permanent_approval(role, expected)?,
                    )?
                {
                    return Err(HostError::Denied(
                        "Die Freigabe bis zum Widerruf ist für dieses Gerät nicht vermerkt.".into(),
                    ));
                }
                if !action.requires_catalog_review() {
                    return catalog.with_exact_records(&[&self.record], || {
                        if wait {
                            self.store
                                .grant(&self.member, expected, expires_at, capabilities)
                        } else {
                            self.store
                                .try_grant(&self.member, expected, expires_at, capabilities)
                        }
                    });
                }
                crate::personal_uia_cycle::require_local_writer(self)?;
                let records =
                    harw_session_host::record::RecordStore::new(&self.remote_dir.join("host"));
                let epoch = records.durable_epoch()?;
                let (_, store) = self.store_at_epoch(epoch)?;
                records
                    .with_stable_epoch(epoch.get(), || {
                        catalog.with_exact_records(&[&self.record], || {
                            // First, because it also binds every other scope.
                            if action.controls_work() {
                                return store.try_publish_control_grant(
                                    &self.member,
                                    expected,
                                    expires_at,
                                    capabilities,
                                    HostRights {
                                        start: action.start(),
                                        answer: action.answer(),
                                        sessions: action.sessions(),
                                    },
                                    &self.record,
                                );
                            }
                            if capabilities.contains(&AssistantCapability::ManageDevices) {
                                return store.try_publish_devices_grant(
                                    &self.member,
                                    expected,
                                    expires_at,
                                    capabilities,
                                    &self.record,
                                );
                            }
                            if capabilities.contains(&AssistantCapability::ManageLifecycle) {
                                return store.try_publish_lifecycle_grant(
                                    &self.member,
                                    expected,
                                    expires_at,
                                    capabilities,
                                    &self.record,
                                );
                            }
                            if capabilities.contains(&AssistantCapability::Configure) {
                                return store.try_publish_settings_grant(
                                    &self.member,
                                    expected,
                                    expires_at,
                                    capabilities,
                                    &self.record,
                                );
                            }
                            store.try_publish_coordinator_grant(
                                &self.member,
                                expected,
                                expires_at,
                                capabilities,
                            )
                        })
                    })
                    .ok_or(HostError::Revoked)?
            }
            Action::Revoke => {
                let expected = expected.ok_or(HostError::NotFound)?;
                let mut revision = None;
                self.registry.with_current_member(&self.member, &mut || {
                    revision = Some(self.store.revoke(&self.member.device, expected)?);
                    Ok(())
                })?;
                revision.ok_or(HostError::Revoked)
            }
        }
    }
}

/// The caller holds the remote policy guard. Membership and the pinned
/// peer key are checked independently by the registry and grant store.
pub(crate) fn active_device(
    remote: &Path,
    member: &VerifiedUserMembership,
) -> Result<harw_node_listener::DeviceRecord, HostError> {
    let scan = DeviceRegistry::new(remote)
        .scan_bounded(1024 * 1024)
        .map_err(|_| HostError::Revoked)?;
    let mut records = scan
        .records
        .into_iter()
        .filter(|row| row.device == member.device || row.node_id == member.node);
    let row = records.next().ok_or(HostError::Revoked)?;
    if !scan.rejected.is_empty()
        || records.next().is_some()
        || row.revoked
        || row.device != member.device
        || row.node_id != member.node
        || row.tenant != member.tenant
    {
        return Err(HostError::Revoked);
    }
    Ok(row)
}

/// Whether an Owner device may use a grant until revocation. Timed grants keep
/// their own checks. For the access of any device use
/// [`crate::device_access::permanent_access_current`], which asks this first
/// and also knows the permanent approvals of other devices.
pub(crate) fn require_permanent_owner(
    remote: &Path,
    member: &VerifiedUserMembership,
    expires_at: Timestamp,
) -> Result<(), HostError> {
    if expires_at == UNTIL_REVOKED && active_device(remote, member)?.tier != PermissionTier::Owner {
        return Err(HostError::Revoked);
    }
    Ok(())
}

pub(crate) fn require_delegate_owner(
    remote: &Path,
    member: &VerifiedUserMembership,
) -> Result<(), HostError> {
    let row = active_device(remote, member)?;
    if row.tier != PermissionTier::Owner || !row.approve_optin {
        return Err(HostError::Denied(
            "Der Aufgabenstart erfordert ein aktives Owner-Gerät mit approve.".into(),
        ));
    }
    Ok(())
}

/// The one change for a device with this role. `default` is the stored default
/// of the role, needed only when the operator gave no end.
fn chosen_action<'a>(
    now: Timestamp,
    capabilities: &'a [AssistantCapability],
    rights: HostRights<'a>,
    term: ChosenTerm,
    tier: PermissionTier,
    default: Option<Term>,
    confirmed: bool,
) -> Result<Action<'a>, String> {
    if tier == PermissionTier::Owner {
        return match term {
            ChosenTerm::At(_) | ChosenTerm::For(_) => Err(OWNER_WITHOUT_END.into()),
            ChosenTerm::UntilRevoked | ChosenTerm::RoleDefault => Ok(Action::OwnerUntilRevoked {
                capabilities,
                start: rights.start,
                answer: rights.answer,
                sessions: rights.sessions,
            }),
        };
    }
    if !rights.start.is_empty() || rights.answer || rights.sessions.is_some() {
        return Err(WORK_RIGHTS_PERMANENT.into());
    }
    let permanent = Action::DeviceUntilRevoked {
        capabilities,
        role: tier,
    };
    let seconds = match term {
        ChosenTerm::At(expires_at) => {
            return Ok(Action::Grant {
                expires_at,
                capabilities,
            });
        }
        ChosenTerm::UntilRevoked => return Ok(permanent),
        ChosenTerm::For(seconds) => seconds,
        ChosenTerm::RoleDefault => match default {
            Some(Term::UntilRevoked) => return Ok(permanent),
            Some(Term::Seconds(seconds)) => seconds,
            None => return Err("Für diese Rolle ist keine Standarddauer hinterlegt.".into()),
        },
    };
    if confirmed {
        return Err(CONFIRM_ABSOLUTE.into());
    }
    // Whole seconds, so that the printed end is exactly the confirmed one.
    let expires_at = now
        .as_second()
        .checked_add(i64::from(seconds))
        .and_then(|unix| Timestamp::from_second(unix).ok())
        .ok_or("Der Ablaufzeitpunkt ist ungültig.")?;
    Ok(Action::Grant {
        expires_at,
        capabilities,
    })
}

/// Grants without a start list keep their earlier confirmation.
fn bind_start(exact: Vec<u8>, start: &[WorkStart]) -> Result<Vec<u8>, String> {
    if start.is_empty() {
        return Ok(exact);
    }
    serde_json::to_vec(&(
        "harw.personal-uia.work-start-grant/v1",
        ContentDigest::of(&exact),
        start,
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.".into())
}

/// Grants without the answer right keep their earlier confirmation.
fn bind_answer(exact: Vec<u8>, answer: bool) -> Result<Vec<u8>, String> {
    if !answer {
        return Ok(exact);
    }
    serde_json::to_vec(&(
        "harw.personal-uia.approval-answer-grant/v1",
        ContentDigest::of(&exact),
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.".into())
}

/// Grants without session access keep their earlier confirmation.
fn bind_sessions(exact: Vec<u8>, access: Option<&SessionAccess>) -> Result<Vec<u8>, String> {
    let Some(access) = access else {
        return Ok(exact);
    };
    serde_json::to_vec(&(
        "harw.personal-uia.session-observation-grant/v1",
        ContentDigest::of(&exact),
        access,
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.".into())
}

fn review_token(
    payload: &[u8],
    action: Action<'_>,
    catalog: &PersonalUiaRecord,
) -> Result<ContentDigest, String> {
    let review = change_token(payload, action, catalog)?;
    let Some(role) = action.bound_role() else {
        return Ok(review);
    };
    // The same rights until revocation mean something else for another role.
    let bound = serde_json::to_vec(&("harw.personal-uia.device-permanent-review/v1", review, role))
        .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
    Ok(ContentDigest::of(&bound))
}

fn change_token(
    payload: &[u8],
    action: Action<'_>,
    catalog: &PersonalUiaRecord,
) -> Result<ContentDigest, String> {
    let review = ContentDigest::of(payload);
    if !action.requires_catalog_review() {
        return Ok(review);
    }
    let bound = if let Some(scope) = action.delegation_scope() {
        serde_json::to_vec(&(
            "harw.personal-uia.delegate-cycle-review/v1",
            review,
            catalog,
            scope,
        ))
    } else {
        serde_json::to_vec(&(
            "harw.personal-uia.coordinator-grant-review/v1",
            review,
            catalog,
        ))
    }
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
    Ok(ContentDigest::of(&bound))
}

/// Timed grants only. The owner chooses their end, at most `MAX_TIMED_GRANT`
/// ahead. Grant rows, proofs and the installed gateway share the v1 timestamp
/// representation and reserve its upper bound `UNTIL_REVOKED` for a separately
/// reviewed permanent grant. The --expires-at path must never accept that value.
fn check_expiry(now: Timestamp, expires_at: Timestamp) -> Result<(), HostError> {
    if expires_at == UNTIL_REVOKED || expires_at <= now {
        return Err(HostError::Denied(
            "Die Freigabe muss in der Zukunft ablaufen.".into(),
        ));
    }
    if now
        .checked_add(MAX_TIMED_GRANT)
        .is_ok_and(|latest| expires_at > latest)
    {
        return Err(HostError::Denied(
            "Eine zeitlich begrenzte Freigabe darf höchstens 366 Tage dauern.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn open_child(parent: &File, name: &str) -> io::Result<File> {
    let child = open_dir_at(parent.as_fd(), Path::new(name))?;
    ensure_owned_directory(&child)?;
    if child.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            STORAGE_ERROR,
        ));
    }
    Ok(child)
}

/// Whether `current` is the assistant of `opened` on the same or a later
/// configuration. A handover or a restore moves the custody and ends this.
fn continues(opened: &PersonalUiaRecord, current: &PersonalUiaRecord) -> bool {
    current.is_active()
        && current.instance == opened.instance
        && current.coordinator_node == opened.coordinator_node
        && current.coordinator_key == opened.coordinator_key
        && current.canonical_session == opened.canonical_session
        && current.definition == opened.definition
        && current.lifecycle.host == opened.lifecycle.host
        && current.lifecycle.minimum_epoch == opened.lifecycle.minimum_epoch
        && (current == opened || current.config_revision > opened.config_revision)
}

fn directory_identity(directory: &File) -> io::Result<(u64, u64)> {
    let metadata = directory.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Only the owner of a stored row. The store validates everything else.
#[derive(Deserialize)]
struct GrantOwner {
    device: DeviceId,
}

/// Bounds the first look at a row. The store applies its own limit afterwards.
const MAX_GRANT_BYTES: u64 = 8 * 1024;

fn stored_grants(
    directory: &File,
    store: &PersonalUiaGrantStore,
) -> Result<Vec<(DeviceId, PersonalUiaGrantState)>, HostError> {
    Ok(grant_inventory(directory, store)?
        .into_iter()
        .map(|(device, state, _)| (device, state))
        .collect())
}

/// Every stored grant with the time of its last write, or `None` when the
/// file system does not know it. `store` must be a maintenance store of the
/// same directory. This takes no lock and creates nothing.
pub(crate) fn grant_inventory(
    directory: &File,
    store: &PersonalUiaGrantStore,
) -> Result<Vec<(DeviceId, PersonalUiaGrantState, Option<Timestamp>)>, HostError> {
    let unreadable = || HostError::Storage(STORAGE_ERROR.into());
    let names = read_dir_names(directory.as_fd())?;
    if names.len() > MAX_NAMES {
        return Err(unreadable());
    }
    let mut files = 0;
    let mut rows = BTreeMap::new();
    for name in names {
        let name = name.to_str().ok_or_else(unreadable)?;
        if name == ".uia-grants.lock" || unfinished_grant(name) {
            continue;
        }
        if !name.starts_with("grant-") || !name.ends_with(".json") {
            return Err(unreadable());
        }
        files += 1;
        let path = Path::new(name);
        let file = open_beneath(directory.as_fd(), path, OpenMode::read_only())?;
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(MAX_GRANT_BYTES + 1).read_to_end(&mut bytes)?;
        let metadata = file.metadata()?;
        if bytes.len() as u64 > MAX_GRANT_BYTES
            || metadata.nlink() != 1
            || !same_file_at(directory.as_fd(), path, &file)?
        {
            return Err(unreadable());
        }
        let GrantOwner { device } = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        let state = store
            .administrative_state(&device)?
            .ok_or_else(unreadable)?;
        let changed_at = metadata
            .modified()
            .ok()
            .and_then(|time| Timestamp::try_from(time).ok());
        rows.insert(device.as_str().to_owned(), (device, state, changed_at));
    }
    // A second file for a device would be an unlisted grant.
    if rows.len() != files {
        return Err(unreadable());
    }
    Ok(rows.into_values().collect())
}

/// A temporary file of an interrupted atomic write. The store never reads it.
fn unfinished_grant(name: &str) -> bool {
    name.strip_prefix(".grant-")
        .and_then(|name| name.strip_suffix(".tmp"))
        .is_some_and(|name| name.contains(".json."))
}

fn withdraw_grants(directory: &File, store: &PersonalUiaGrantStore) -> Result<(), HostError> {
    for (device, state) in stored_grants(directory, store)? {
        if !state.revoked {
            store.revoke(&device, state.revision)?;
        }
    }
    directory.sync_all()?;
    Ok(())
}

/// Shared projection for a reviewed change and the exact device inventory.
/// A revocation has no proposed expiry and must not look like a new grant.
#[derive(Serialize)]
pub(crate) struct GrantTerm {
    expires_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until_revoked: Option<bool>,
}

impl GrantTerm {
    pub(crate) fn new(expiry: Option<Timestamp>) -> Self {
        let until_revoked = expiry == Some(UNTIL_REVOKED);
        Self {
            expires_at: expiry.filter(|_| !until_revoked),
            until_revoked: until_revoked.then_some(true),
        }
    }

    fn is_until_revoked(&self) -> bool {
        self.until_revoked.is_some()
    }

    pub(crate) fn label(&self) -> Option<String> {
        if self.is_until_revoked() {
            Some("bis zum Widerruf".to_owned())
        } else {
            self.expires_at.map(|time| format!("Ablauf {time}"))
        }
    }
}

#[derive(Serialize)]
struct Report<'a> {
    version: u8,
    state: &'static str,
    action: &'static str,
    profile: &'a str,
    node: &'a str,
    instance_id: &'a str,
    device: &'a str,
    membership_revision: u64,
    expected_grant_revision: Option<NonZeroU64>,
    previous_grant_revoked: Option<bool>,
    grant_revision: Option<NonZeroU64>,
    #[serde(flatten)]
    term: GrantTerm,
    capabilities: &'a [AssistantCapability],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    work_start: &'a [WorkStart],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    answer_approvals: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_access: Option<&'a SessionAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delegation_scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<&'a str>,
    #[serde(skip)]
    previous_capabilities: Option<&'a [AssistantCapability]>,
    #[serde(skip)]
    reviewed_catalog: Option<&'a PersonalUiaRecord>,
    /// The role a permanent grant of a device that is no Owner device needs.
    #[serde(skip)]
    role: Option<PermissionTier>,
    /// Only shown as text. Tools build their own call from the fields.
    #[serde(skip)]
    confirm_command: Option<String>,
}

pub(crate) fn capability_labels(capabilities: &[AssistantCapability]) -> String {
    use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

    [
        (Discover, "Ansicht"),
        (ReadConversation, "Gesprächsverlauf"),
        (SendMessage, "Nachrichtenversand"),
        (ObserveActivity, "Lesen des Auftragsstatus"),
        (AssistantCapability::DelegateTasks, DELEGATION_SCOPE),
        (
            AssistantCapability::ManageLifecycle,
            "Diese Instanz pausieren und fortsetzen",
        ),
        (
            AssistantCapability::Configure,
            "Explizit bestätigte Modelle und Denkstufen anzeigen und wählen",
        ),
        (
            AssistantCapability::ReadPersonaRevision,
            "Abruf des Anzeigenamens und der Persona-Revisionsnummer",
        ),
        (
            AssistantCapability::ManageDevices,
            "Geräte mit Zugriff auf diese Instanz auflisten und ihnen den Zugriff entziehen",
        ),
        (
            AssistantCapability::CancelTasks,
            "Laufende Aufträge dieser Instanz stoppen",
        ),
        (
            AssistantCapability::SteerTasks,
            "Laufende Aufträge dieser Instanz pausieren, fortsetzen und anweisen",
        ),
    ]
    .into_iter()
    .filter_map(|(capability, label)| capabilities.contains(&capability).then_some(label))
    .collect::<Vec<_>>()
    .join(", ")
}

/// Exactly which sessions a device may see or act on, and how.
fn session_access_text(access: &SessionAccess) -> String {
    use AssistantSessionRight::{
        ApprovalNotices, Cancel, Follow, ObserveMetadata, ReadHistory, Steer,
    };

    let rights: Vec<_> = access
        .rights
        .iter()
        .map(|right| match right {
            ObserveMetadata => "Name, Status und Zeiten ansehen",
            ReadHistory => "Gesprächsverlauf lesen",
            Follow => "laufend mitverfolgen",
            ApprovalNotices => "Hinweise auf offene Freigaben erhalten",
            Steer => "Anweisungen hineinschicken",
            Cancel => "die laufende Antwort beenden",
        })
        .collect();
    let scope = match &access.scope {
        AssistantSessionScope::All {} => "alle Sitzungen dieses Servers, auch künftige".to_owned(),
        AssistantSessionScope::Selected { sessions } => sessions
            .iter()
            .map(|session| session.as_str().escape_default().to_string())
            .collect::<Vec<_>>()
            .join(", "),
    };
    let notices = if access.rights.contains(&ApprovalNotices) {
        "\nEin Hinweis auf eine offene Freigabe erlaubt nie, sie zu beantworten."
    } else {
        ""
    };
    let steer = if access.rights.contains(&Steer) {
        "\nEine Anweisung erscheint sichtbar im Chat und läuft mit den Rechten dieses Chats. Offene Freigaben beantwortet sie nie."
    } else {
        ""
    };
    let follow = if access.rights.contains(&Follow) && !access.rights.contains(&ReadHistory) {
        "\nOhne das Recht auf den Gesprächsverlauf zeigt das Mitverfolgen nur den Status."
    } else {
        ""
    };
    format!(
        "\nSitzungen dieses Servers: {}\nFreigegebene Sitzungen: {scope}{notices}{steer}{follow}",
        rights.join(", ")
    )
}

impl Report<'_> {
    fn text(&self) -> String {
        let action = if self.action == "grant" {
            format!("{} freigeben", capability_labels(self.capabilities))
        } else {
            "Freigabe widerrufen".to_owned()
        };
        let confirm = self.confirmation.map_or_else(
            || {
                if self.action == "revoke" && self.previous_grant_revoked == Some(true) {
                    "Freigabe war bereits widerrufen.".to_owned()
                } else {
                    "Bestätigte Änderung gespeichert.".to_owned()
                }
            },
            |token| {
                let command = self
                    .confirm_command
                    .as_ref()
                    .map_or_else(String::new, |command| {
                        format!("\nVollständiger Befehl zum Bestätigen:\n{command}")
                    });
                format!("Bestätigung für --confirm: {token}{command}")
            },
        );
        let previous = self
            .previous_capabilities
            .map_or_else(String::new, |capabilities| {
                let revoked = if self.previous_grant_revoked == Some(true) {
                    " (widerrufen)"
                } else {
                    ""
                };
                let replacement = if self.action == "grant" {
                    "\nDie neue Gerätefreigabe ersetzt die bisherige vollständig."
                } else {
                    ""
                };
                format!(
                    "\nBisher gespeichert: {}{revoked}{replacement}",
                    capability_labels(capabilities)
                )
            });
        let catalog = self.reviewed_catalog.map_or_else(String::new, |record| {
            let model = record.model_route.as_ref().map_or_else(
                || "keine konfiguriert".to_owned(),
                |route| {
                    format!(
                        "{} / {}",
                        route.provider.as_str().escape_default(),
                        route.model.as_str().escape_default(),
                    )
                },
            );
            let menu = if self.capabilities.contains(&AssistantCapability::Configure) {
                format!(
                    "\nModellauswahl für dieses Gerät: {}",
                    crate::personal_uia_model::device_choices_text(record.profile_policy.as_ref())
                )
            } else {
                String::new()
            };
            format!(
                "\nKonfigurationsrevision: {}\nAktuelle Modellroute: {model}{menu}",
                record.config_revision,
            )
        });
        let start = if self.work_start.is_empty() {
            String::new()
        } else {
            let directories: Vec<_> = self
                .work_start
                .iter()
                .map(|entry| {
                    format!(
                        "{} ({})",
                        entry.name.escape_default(),
                        entry.path.display().to_string().escape_debug()
                    )
                })
                .collect();
            format!(
                "\nNeue Aufträge aus dem Gespräch starten in: {}",
                directories.join(", ")
            )
        };
        let answer = if self.answer_approvals {
            "\nOffene Rückfragen und Freigaben der Aufträge dieser Instanz beantworten: erlaubt"
        } else {
            ""
        };
        let sessions = self
            .session_access
            .map_or_else(String::new, session_access_text);
        let expiry = self
            .term
            .label()
            .map_or_else(String::new, |label| format!("\nGültigkeit: {label}"));
        let permanent = if self.action == "grant" && self.term.is_until_revoked() {
            // Without an approved menu the settings scope binds the fixed route
            // or the followed policy and gives only a view of the model.
            let view_only = self.reviewed_catalog.is_some_and(|record| {
                record
                    .profile_policy
                    .as_ref()
                    .is_none_or(|policy| policy.device_choices.is_none())
            });
            let model = if !self.capabilities.contains(&AssistantCapability::Configure) {
                ""
            } else if view_only {
                "\nOhne bestätigte Modellauswahl zeigt das Recht zur Modellwahl nur das aktuelle Modell. Es bleibt beim Pausieren und Fortsetzen erhalten, bei einer Profilbindung auch nach einem Modellwechsel im Profil. Änderst du die feste Modellroute oder die Profilbindung oder bestätigst du eine Modellauswahl, ist eine neue Freigabe nötig."
            } else {
                "\nEine geänderte Modellauswahl am Server beendet nur das Recht zur Modellwahl. Dafür ist dann eine neue Freigabe nötig."
            };
            let rest = if self.role.is_some() {
                "sich die Rolle dieses Geräts ändert"
            } else {
                "das Gerät kein Owner-Gerät mehr ist"
            };
            format!(
                "\nAlle genannten Rechte bleiben gültig, bis du sie widerrufst. Sie ruhen, sobald {rest}, und enden mit seiner Mitgliedschaft.\nWiderruf: harw uia revoke-personal --device {} --instance {}, danach mit --confirm TOKEN bestätigen.{model}",
                self.device.escape_default(),
                self.instance_id.escape_default(),
            )
        } else {
            String::new()
        };
        let revision = self
            .grant_revision
            .or(self.expected_grant_revision)
            .map_or_else(|| "keine".to_owned(), |revision| revision.to_string());
        format!(
            "Personal UIA · {action}\nProfil: {}\nCoordinator: {}\nInstanz: {}\nGerät: {} (Mitgliedschaftsrevision {})\nFreigaberevision: {revision}{start}{answer}{sessions}{expiry}{permanent}{previous}{catalog}\n{confirm}",
            self.profile.escape_default(),
            self.node.escape_default(),
            self.instance_id.escape_default(),
            self.device.escape_default(),
            self.membership_revision,
        )
    }
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    #[test]
    fn text_preview_lists_activity_for_read_only_and_combined_grants() {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        let preview = |capabilities: &[AssistantCapability]| {
            Report {
                version: 1,
                state: "preview",
                action: "grant",
                profile: "profile",
                node: "coordinator",
                instance_id: "assistant",
                device: "phone",
                membership_revision: 1,
                expected_grant_revision: None,
                previous_grant_revoked: None,
                grant_revision: None,
                term: GrantTerm::new(None),
                capabilities,
                work_start: &[],
                answer_approvals: false,
                session_access: None,
                delegation_scope: capabilities
                    .contains(&AssistantCapability::DelegateTasks)
                    .then_some(DELEGATION_SCOPE),
                confirmation: Some("review-token"),
                previous_capabilities: None,
                reviewed_catalog: None,
                role: None,
                confirm_command: None,
            }
            .text()
        };

        let activity_only = preview(&[Discover, ObserveActivity]);
        assert!(activity_only.contains("Lesen des Auftragsstatus"));
        assert!(!activity_only.contains("Gesprächsverlauf"));
        assert!(!activity_only.contains("Nachrichtenversand"));
        assert!(
            preview(&[Discover, ReadConversation, ObserveActivity])
                .contains("Lesen des Auftragsstatus")
        );
        assert!(
            preview(&[Discover, ReadConversation, SendMessage, ObserveActivity])
                .contains("Lesen des Auftragsstatus")
        );
        assert!(!preview(SEND_MESSAGES).contains("Auftragsstatus"));
        let revision = preview(&[Discover, AssistantCapability::ReadPersonaRevision]);
        assert!(revision.contains("Abruf des Anzeigenamens und der Persona-Revisionsnummer"));
        assert!(!revision.contains("Gesprächsverlauf"));
        assert!(!revision.contains("Nachrichtenversand"));
        assert!(!revision.contains("Auftragsstatus"));
        assert!(!revision.contains(DELEGATION_SCOPE));
    }

    fn review_catalog() -> TestResult<PersonalUiaRecord> {
        use harw_protocol::uia::{AssistantInstanceKey, DefinitionRef};
        use harw_session_host::uia_catalog::PersonalUiaModelRoute;
        use harw_types::{ModelId, NodeId, ProviderId, SessionId, TenantId};

        let node = NodeId::try_from_str("fixture-node").map_err(ctx("fixture node"))?;
        Ok(PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("fixture-personal-uia")
                    .map_err(ctx("fixture instance"))?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")
                        .map_err(ctx("fixture tenant"))?,
                    user_id: "fixture-user".to_owned(),
                },
            },
            coordinator_node: node,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.agent.personal@1".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("fixture-provider")
                    .map_err(ctx("fixture provider"))?,
                model: ModelId::try_from_str("fixture-model").map_err(ctx("fixture model"))?,
            }),
        })
    }

    #[test]
    fn admitted_work_continues_only_on_a_later_configuration_of_the_same_assistant() -> TestResult {
        use harw_session_host::uia_catalog::{PersonalUiaModelRoute, PersonalUiaState};
        use harw_types::ModelId;

        let revision = |number| some_or(NonZeroU64::new(number), "revision");
        let mut opened = review_catalog()?;
        opened.config_revision = revision(2)?;
        let mut later = opened.clone();
        later.config_revision = revision(3)?;
        later.model_route = Some(PersonalUiaModelRoute {
            model: ModelId::try_from_str("another-model").map_err(ctx("other model"))?,
            ..some_or(opened.model_route.clone(), "fixture route")?
        });
        assert!(continues(&opened, &opened));
        assert!(continues(&opened, &later));

        let changed = |change: &dyn Fn(&mut PersonalUiaRecord)| {
            let mut record = later.clone();
            change(&mut record);
            continues(&opened, &record)
        };
        assert!(changed(&|_| {}));
        assert!(!changed(
            &|record| record.lifecycle.state = PersonalUiaState::Paused
        ));
        assert!(!changed(
            &|record| record.lifecycle.state = PersonalUiaState::Retired
        ));
        assert!(!changed(&|record| {
            record.definition.digest = ContentDigest::of(b"another definition");
        }));
        assert!(!changed(
            &|record| record.canonical_session = SessionId::new()
        ));
        assert!(!changed(&|record| record.coordinator_key = [2; 32]));
        assert!(!changed(&|record| {
            record.lifecycle.host = Some(ContentDigest::of(b"another host"));
        }));
        assert!(!changed(&|record| {
            record.lifecycle.minimum_epoch = Some(NonZeroU64::MIN);
        }));
        // The same revision never stands for two routes, and none comes back.
        assert!(!changed(
            &|record| record.config_revision = opened.config_revision
        ));
        assert!(!changed(&|record| record.config_revision = NonZeroU64::MIN));
        Ok(())
    }

    struct AnyMember;

    impl AssistantMembershipGate for AnyMember {
        fn with_current_member(
            &self,
            _member: &VerifiedUserMembership,
            operation: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            operation()
        }
    }

    #[test]
    fn retirement_lists_and_withdraws_grants_of_every_device() -> TestResult {
        use harw_types::NodeId;
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(ctx("grant directory"))?;
        let record = review_catalog()?;
        let open = || open_private(root.path()).map_err(ctx("open grants"));
        let directory = open()?;
        let store = PersonalUiaGrantStore::from_maintenance_directory(
            open()?,
            record.instance.clone(),
            record.coordinator_node.clone(),
            record.coordinator_key,
            Arc::new(AnyMember),
        )
        .map_err(ctx("grant store"))?;
        assert!(
            stored_grants(&directory, &store)
                .map_err(ctx("empty"))?
                .is_empty()
        );
        let hour = Timestamp::now()
            .checked_add(SignedDuration::from_secs(3600))
            .map_err(ctx("expiry"))?;
        // The listing never asks whether a device is still enrolled.
        for (name, expiry) in [("lost-phone", hour), ("owner-laptop", UNTIL_REVOKED)] {
            let member = VerifiedUserMembership {
                user_id: record.instance.scope.user_id.clone(),
                tenant: record.instance.scope.tenant.clone(),
                device: DeviceId::try_from_str(name).map_err(ctx("device"))?,
                node: NodeId::try_from_str(name).map_err(ctx("node"))?,
                key_fingerprint: [7; 32],
                issued_revision: 1,
            };
            store
                .grant(&member, None, expiry, DISCOVER)
                .map_err(ctx("grant"))?;
        }
        std::fs::write(root.path().join(".grant-a.json.1.2.3.tmp"), b"{").map_err(ctx("temp"))?;
        let rows = stored_grants(&directory, &store).map_err(ctx("list"))?;
        let listed: Vec<_> = rows
            .iter()
            .map(|(device, state)| (device.as_str(), state.expires_at, state.revoked))
            .collect();
        assert_eq!(
            listed,
            [
                ("lost-phone", hour, false),
                ("owner-laptop", UNTIL_REVOKED, false)
            ]
        );

        for _ in 0..2 {
            withdraw_grants(&directory, &store).map_err(ctx("withdraw"))?;
            let rows = stored_grants(&directory, &store).map_err(ctx("read back"))?;
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|(_, state)| state.revoked));
        }

        std::fs::write(root.path().join("copy.json"), b"{}").map_err(ctx("stray"))?;
        assert!(stored_grants(&directory, &store).is_err());
        assert!(withdraw_grants(&directory, &store).is_err());
        Ok(())
    }

    #[test]
    fn typed_grants_keep_observation_independent() -> TestResult {
        use AssistantCapability::{Discover, ObserveActivity, ReadConversation, SendMessage};

        for (read_conversation, send_messages, expected) in [
            (false, false, DISCOVER),
            (true, false, READ_CONVERSATION),
            (true, true, SEND_MESSAGES),
        ] {
            let permissions = GrantPermissions {
                read_conversation,
                send_messages,
                observe_activity: false,
                ..GrantPermissions::default()
            };
            assert_eq!(
                permissions.capabilities().map_err(ctx("without observe"))?,
                expected
            );
            let observed = GrantPermissions {
                observe_activity: true,
                ..permissions
            };
            let mut expected = expected.to_vec();
            expected.push(ObserveActivity);
            assert_eq!(
                observed.capabilities().map_err(ctx("with observe"))?,
                expected.as_slice()
            );
        }
        for observe_activity in [false, true] {
            assert!(
                GrantPermissions {
                    read_conversation: false,
                    send_messages: true,
                    observe_activity,
                    ..GrantPermissions::default()
                }
                .capabilities()
                .is_err()
            );
        }
        assert_eq!(SEND_MESSAGES, &[Discover, ReadConversation, SendMessage]);
        Ok(())
    }

    #[test]
    fn persona_revision_is_independent_of_every_other_grant_option() -> TestResult {
        use AssistantCapability::ReadPersonaRevision;

        for bits in 0..16 {
            let legacy = GrantPermissions {
                read_conversation: bits & 1 != 0,
                send_messages: bits & 2 != 0,
                observe_activity: bits & 4 != 0,
                delegate_tasks: bits & 8 != 0,
                ..GrantPermissions::default()
            };
            let opted_in = GrantPermissions {
                read_persona_revision: true,
                ..legacy
            };
            let Ok(mut expected) = legacy.capabilities() else {
                assert!(opted_in.capabilities().is_err());
                continue;
            };
            assert!(!expected.contains(&ReadPersonaRevision));
            expected.push(ReadPersonaRevision);
            let actual = opted_in.capabilities().map_err(ctx("revision grant"))?;
            assert_eq!(actual, expected);
            assert_eq!(exact_delegate_capabilities(&actual), legacy.delegate_tasks);
            let grant = Action::Grant {
                capabilities: &actual,
                expires_at: Timestamp::MAX,
            };
            assert!(grant.requires_catalog_review());
            assert_eq!(grant.delegation_scope().is_some(), legacy.delegate_tasks);
        }
        Ok(())
    }

    #[test]
    fn typed_delegation_is_explicit_and_needs_the_entire_grant() -> TestResult {
        use AssistantCapability::{
            DelegateTasks, Discover, ObserveActivity, ReadConversation, SendMessage,
        };

        for bits in 0..8 {
            let permissions = GrantPermissions {
                read_conversation: bits & 1 != 0,
                send_messages: bits & 2 != 0,
                observe_activity: bits & 4 != 0,
                ..GrantPermissions::default()
            };
            if let Ok(legacy) = permissions.capabilities() {
                assert!(!legacy.contains(&DelegateTasks));
            }
            let delegated = GrantPermissions {
                delegate_tasks: true,
                ..permissions
            };
            if bits != 7 {
                assert!(delegated.capabilities().is_err());
                continue;
            }
            let granted = delegated.capabilities().map_err(ctx("delegate grant"))?;
            assert_eq!(
                granted.as_slice(),
                &[
                    Discover,
                    ReadConversation,
                    SendMessage,
                    ObserveActivity,
                    DelegateTasks
                ],
            );
            assert!(exact_delegate_capabilities(&granted));
            let mut extra = granted;
            extra.push(AssistantCapability::ManageMemory);
            assert!(!exact_delegate_capabilities(&extra));
        }
        Ok(())
    }

    #[test]
    fn delegation_requires_unique_active_owner_device_with_approval_opt_in() -> TestResult {
        use harw_node_listener::DeviceRecord;
        use harw_types::{NodeId, TenantId};

        let member = VerifiedUserMembership {
            user_id: "fixture".into(),
            tenant: TenantId::try_from_str("fixture").map_err(ctx("tenant"))?,
            device: DeviceId::try_from_str("phone").map_err(ctx("device"))?,
            node: NodeId::try_from_str("phone-node").map_err(ctx("node"))?,
            key_fingerprint: [1; 32],
            issued_revision: 1,
        };
        for (tier, approve_optin, eligible) in [
            (PermissionTier::Owner, false, false),
            (PermissionTier::Maintainer, true, false),
            (PermissionTier::Owner, true, true),
        ] {
            let root = tempfile::tempdir().map_err(ctx("temporary registry"))?;
            let registry = DeviceRegistry::new(root.path());
            let record = DeviceRecord {
                node_id: member.node.clone(),
                device: member.device.clone(),
                tenant: member.tenant.clone(),
                tier,
                revoked: false,
                label: "fixture".into(),
                approve_optin,
            };
            registry.enroll(&record).map_err(ctx("enroll device"))?;
            let check = || require_delegate_owner(root.path(), &member);
            assert_eq!(check().is_ok(), eligible);
            if eligible {
                let mut other = member.clone();
                other.tenant = TenantId::try_from_str("other").map_err(ctx("other tenant"))?;
                assert!(require_delegate_owner(root.path(), &other).is_err());
                registry
                    .set_tier(&member.device, PermissionTier::Maintainer)
                    .map_err(ctx("downgrade device"))?;
                assert!(check().is_err());
                registry
                    .set_tier(&member.device, PermissionTier::Owner)
                    .map_err(ctx("restore device tier"))?;
                check().map_err(ctx("restored owner"))?;
                registry
                    .mark_revoked(&member.device)
                    .map_err(ctx("revoke device"))?;
                assert!(check().is_err());
                registry.enroll(&record).map_err(ctx("ambiguous device"))?;
                assert!(check().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn owner_grant_until_revoked_keeps_every_right_and_its_review() -> TestResult {
        let expires_at = Timestamp::UNIX_EPOCH;
        let mut valid = 0;
        for bits in 0..1_u16 << 10 {
            let permissions = GrantPermissions {
                read_conversation: bits & 1 != 0,
                send_messages: bits & 2 != 0,
                observe_activity: bits & 4 != 0,
                delegate_tasks: bits & 8 != 0,
                read_persona_revision: bits & 16 != 0,
                configure: bits & 32 != 0,
                manage_lifecycle: bits & 64 != 0,
                manage_devices: bits & 128 != 0,
                cancel_tasks: bits & 256 != 0,
                steer_tasks: bits & 512 != 0,
                answer_approvals: false,
            };
            let Ok(capabilities) = permissions.capabilities() else {
                continue;
            };
            valid += 1;
            let timed = Action::Grant {
                expires_at,
                capabilities: &capabilities,
            };
            let permanent = Action::OwnerUntilRevoked {
                capabilities: &capabilities,
                start: &[],
                answer: false,
                sessions: None,
            };
            assert_eq!(permanent.label(), timed.label());
            assert_eq!(permanent.capabilities(), timed.capabilities());
            assert_eq!(permanent.delegation_scope(), timed.delegation_scope());
            assert_eq!(
                permanent.requires_catalog_review(),
                timed.requires_catalog_review()
            );
            assert_eq!(permanent.expiry(), Some(UNTIL_REVOKED));
            permanent
                .check_lifetime(Timestamp::now())
                .map_err(ctx("grant until revocation"))?;
            assert!(timed.check_lifetime(Timestamp::now()).is_err());
        }
        // 6 read, send and observe sets, 2 of them with Configure, plus
        // delegation with and without it. The 6 sets with chat rights can also
        // manage devices. Each has two independent rights. To stop, to steer
        // or both needs read, send and observe, with 5 free rights left.
        assert_eq!(valid, (6 + 2 + 2 + 6) * 4 + 3 * 32);
        Ok(())
    }

    #[test]
    fn rights_over_work_are_the_last_ones_and_need_the_sight_of_it() -> TestResult {
        let all = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            observe_activity: true,
            delegate_tasks: true,
            manage_devices: true,
            cancel_tasks: true,
            steer_tasks: true,
            ..GrantPermissions::default()
        };
        let capabilities = all.capabilities().map_err(ctx("every right"))?;
        let before = GrantPermissions {
            cancel_tasks: false,
            steer_tasks: false,
            ..all
        }
        .capabilities()
        .map_err(ctx("previous rights"))?;
        let (kept, added) = capabilities.split_at(before.len());
        assert_eq!(kept, before);
        assert_eq!(
            added,
            [
                AssistantCapability::CancelTasks,
                AssistantCapability::SteerTasks
            ]
        );
        assert!(exact_delegate_capabilities(&capabilities));
        assert!(capability_labels(added).contains("stoppen"));
        for (cancel_tasks, flag) in [
            (true, "--allow-cancel-tasks"),
            (false, "--allow-steer-tasks"),
        ] {
            let incomplete = GrantPermissions {
                read_conversation: true,
                send_messages: true,
                cancel_tasks,
                steer_tasks: !cancel_tasks,
                ..GrantPermissions::default()
            };
            assert!(
                incomplete.capabilities().is_err_and(
                    |error| error.contains(flag) && error.contains("--observe-activity")
                )
            );
        }
        Ok(())
    }

    #[test]
    fn start_directories_have_distinct_plain_names_and_their_own_confirmation() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("directories"))?;
        let make = |path: &str| -> TestResult<PathBuf> {
            let path = root.path().join(path);
            std::fs::create_dir_all(&path).map_err(ctx("directory"))?;
            Ok(path)
        };
        let (notes, again, spaced) = (make("notes")?, make("other/notes")?, make("a b")?);
        let start = work_starts(std::slice::from_ref(&notes)).map_err(ctx("one directory"))?;
        assert_eq!(start[0].name, "notes");
        assert!(work_starts(&[notes.clone(), again]).is_err());
        assert!(work_starts(&[spaced]).is_err());
        assert!(work_starts(&[root.path().join("absent")]).is_err());
        assert!(work_starts(&vec![notes; MAX_WORK_STARTS + 1]).is_err());

        // Without a list every earlier confirmation stays the same.
        let bind =
            |start: &[WorkStart]| bind_start(b"exact".to_vec(), start).map_err(ctx("confirmation"));
        assert_eq!(bind(&[])?, b"exact");
        assert_ne!(bind(&start)?, b"exact");

        // Only an Owner device can get the right, and only without an end.
        let now = Timestamp::now();
        let choose = |term, tier| {
            let rights = HostRights {
                start: &start,
                answer: false,
                sessions: None,
            };
            chosen_action(now, SEND_MESSAGES, rights, term, tier, None, false)
        };
        assert!(
            choose(ChosenTerm::UntilRevoked, PermissionTier::Owner)
                .is_ok_and(|action| action.controls_work() && action.start().len() == 1)
        );
        assert!(choose(ChosenTerm::UntilRevoked, PermissionTier::Operator).is_err());
        assert!(choose(ChosenTerm::At(now), PermissionTier::Operator).is_err());
        Ok(())
    }

    #[test]
    fn the_answer_right_is_no_capability_and_has_its_own_confirmation() -> TestResult {
        use clap::Parser as _;

        let without = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            observe_activity: true,
            ..GrantPermissions::default()
        };
        let with = GrantPermissions {
            answer_approvals: true,
            ..without
        };
        let capabilities = with.capabilities().map_err(ctx("answer right"))?;
        assert_eq!(
            capabilities,
            without.capabilities().map_err(ctx("previous rights"))?
        );
        for incomplete in [
            GrantPermissions {
                observe_activity: false,
                ..with
            },
            GrantPermissions {
                send_messages: false,
                ..with
            },
        ] {
            assert!(
                incomplete
                    .capabilities()
                    .is_err_and(|error| error.contains("--allow-approval-answers"))
            );
        }

        // Only an Owner device can get the right, and only without an end.
        let now = Timestamp::now();
        let choose = |term, tier| {
            let rights = HostRights {
                start: &[],
                answer: true,
                sessions: None,
            };
            chosen_action(now, &capabilities, rights, term, tier, None, false)
        };
        let action = choose(ChosenTerm::UntilRevoked, PermissionTier::Owner)
            .map_err(ctx("owner until revoked"))?;
        assert!(action.answer() && action.controls_work() && action.requires_catalog_review());
        for (term, tier) in [
            (ChosenTerm::UntilRevoked, PermissionTier::Operator),
            (ChosenTerm::At(now), PermissionTier::Operator),
            (ChosenTerm::For(3600), PermissionTier::Operator),
            (ChosenTerm::At(now), PermissionTier::Owner),
            (ChosenTerm::For(3600), PermissionTier::Owner),
        ] {
            assert!(choose(term, tier).is_err());
        }

        // Without the right every earlier confirmation stays the same.
        let bind = |answer| bind_answer(b"exact".to_vec(), answer).map_err(ctx("confirmation"));
        assert_eq!(bind(false)?, b"exact");
        assert_ne!(bind(true)?, b"exact");

        let device = DeviceId::try_from_str("phone").map_err(ctx("device"))?;
        let token = ContentDigest::of(b"token").to_string();
        let shown = confirm_command(
            &GlobalArgs::default(),
            &device,
            Some("assistant"),
            with,
            action,
            &token,
        )
        .ok_or(crate::test_support::TestError::Missing("confirm command"))?;
        assert!(shown.contains(" --allow-approval-answers --until-revoked "));
        crate::cli::Cli::try_parse_from(shown.split(' ')).map_err(ctx("shown command"))?;
        Ok(())
    }

    #[test]
    fn session_access_is_one_canonical_owner_right_with_its_own_confirmation() -> TestResult {
        use AssistantSessionRight::{
            ApprovalNotices, Cancel, Follow, ObserveMetadata, ReadHistory, Steer,
        };
        use clap::Parser as _;

        let choose = |rights: &[AssistantSessionRight], selected: &[&str], all| {
            let selected: Vec<String> = selected.iter().map(|id| (*id).to_owned()).collect();
            session_access(SessionChoice {
                rights,
                selected: &selected,
                all,
            })
        };
        let some = |access: Result<Option<SessionAccess>, String>| {
            access
                .map_err(ctx("session access"))?
                .ok_or(crate::test_support::TestError::Missing("session access"))
        };

        // Neither half exists alone, and the two selections exclude each other.
        assert!(choose(&[], &[], false).is_ok_and(|access| access.is_none()));
        assert!(choose(&[], &["s1"], false).is_err());
        assert!(choose(&[], &[], true).is_err());
        assert!(choose(&[Follow], &[], false).is_err());
        assert!(choose(&[Follow], &["s1"], true).is_err());
        assert!(choose(&[Follow], &[""], false).is_err());
        for acting in [Steer, Cancel] {
            let access = some(choose(&[acting], &["s1"], false))?;
            assert!(access.rights == [acting]);
            assert!(choose(&[acting], &[], true).is_err());
            assert!(choose(&[Follow, acting], &[], true).is_err());
        }
        let many: Vec<String> = (0..=ASSISTANT_SESSION_SELECTION)
            .map(|index| format!("session-{index}"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(choose(&[Follow], &many, false).is_err());
        assert!(choose(&[Follow], &many[1..], false).is_ok());
        let long: Vec<String> = (0..ASSISTANT_SESSION_SELECTION)
            .map(|index| format!("{index:0>160}"))
            .collect();
        let long: Vec<&str> = long.iter().map(String::as_str).collect();
        assert!(choose(&[Follow], &long, false).is_err());

        // The order and repetitions of the options do not matter.
        let access = some(choose(
            &[ReadHistory, ObserveMetadata],
            &["s1", "s2"],
            false,
        ))?;
        let again = some(choose(
            &[ObserveMetadata, ReadHistory, ObserveMetadata],
            &["s2", "s1", "s2"],
            false,
        ))?;
        assert!(access == again);
        let bind = |access: Option<&SessionAccess>| {
            bind_sessions(b"exact".to_vec(), access).map_err(ctx("confirmation"))
        };
        assert_eq!(bind(None)?, b"exact");
        assert_eq!(bind(Some(&access))?, bind(Some(&again))?);
        let all = some(choose(&[ObserveMetadata, ReadHistory], &[], true))?;
        assert_ne!(bind(Some(&access))?, bind(Some(&all))?);

        // Only an Owner device can get the right, and only without an end.
        let permissions = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            observe_activity: true,
            ..GrantPermissions::default()
        };
        let capabilities = permissions.capabilities().map_err(ctx("rights"))?;
        let now = Timestamp::now();
        let chosen = |term, tier, access| {
            let rights = HostRights {
                sessions: Some(access),
                ..HostRights::default()
            };
            chosen_action(now, &capabilities, rights, term, tier, None, false)
        };
        let action = chosen(ChosenTerm::UntilRevoked, PermissionTier::Owner, &access)
            .map_err(ctx("owner until revoked"))?;
        assert!(action.sessions() == Some(&access) && !action.answer());
        assert!(action.controls_work() && action.requires_catalog_review());
        for (term, tier) in [
            (ChosenTerm::UntilRevoked, PermissionTier::Operator),
            (ChosenTerm::At(now), PermissionTier::Operator),
            (ChosenTerm::For(3600), PermissionTier::Operator),
            (ChosenTerm::At(now), PermissionTier::Owner),
            (ChosenTerm::For(3600), PermissionTier::Owner),
        ] {
            assert!(chosen(term, tier, &access).is_err());
        }

        // The printed command leads back to exactly the same choice.
        let device = DeviceId::try_from_str("phone").map_err(ctx("device"))?;
        let token = ContentDigest::of(b"token").to_string();
        let notices = some(choose(&[ApprovalNotices, Follow], &[], true))?;
        let acting = some(choose(&[Cancel, Steer], &["s1"], false))?;
        for access in [&access, &notices, &acting] {
            let action = chosen(ChosenTerm::UntilRevoked, PermissionTier::Owner, access)
                .map_err(ctx("owner until revoked"))?;
            let shown = confirm_command(
                &GlobalArgs::default(),
                &device,
                Some("assistant"),
                permissions,
                action,
                &token,
            )
            .ok_or(crate::test_support::TestError::Missing("confirm command"))?;
            let cli =
                crate::cli::Cli::try_parse_from(shown.split(' ')).map_err(ctx("shown command"))?;
            let Some(crate::cli::Command::Uia {
                action:
                    crate::cli::UiaAction::GrantPersonal {
                        allow_session_access,
                        allow_session,
                        allow_all_sessions,
                        ..
                    },
            }) = cli.command
            else {
                return Err(crate::test_support::TestError::Missing("grant command"));
            };
            let rights: Vec<AssistantSessionRight> =
                allow_session_access.into_iter().map(Into::into).collect();
            let parsed = some(session_access(SessionChoice {
                rights: &rights,
                selected: &allow_session,
                all: allow_all_sessions,
            }))?;
            assert!(parsed == *access, "{shown}");
        }

        let text = session_access_text(&access);
        assert!(text.contains("Freigegebene Sitzungen: s1, s2"));
        assert!(!text.contains("erlaubt nie") && !text.contains("nur den Status"));
        let text = session_access_text(&notices);
        assert!(text.contains("alle Sitzungen dieses Servers, auch künftige"));
        assert!(text.contains("erlaubt nie") && text.contains("nur den Status"));
        let text = session_access_text(&acting);
        assert!(text.contains("Anweisungen hineinschicken, die laufende Antwort beenden"));
        assert!(text.contains("mit den Rechten dieses Chats"));
        Ok(())
    }

    #[test]
    fn device_management_is_the_last_right_and_needs_chat() -> TestResult {
        let all = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            read_persona_revision: true,
            configure: true,
            manage_lifecycle: true,
            manage_devices: true,
            ..GrantPermissions::default()
        };
        let capabilities = all.capabilities().map_err(ctx("every right"))?;
        assert_eq!(
            capabilities.last(),
            Some(&AssistantCapability::ManageDevices)
        );
        // Without the new right the reviewed order stays as it was.
        let before = GrantPermissions {
            manage_devices: false,
            ..all
        }
        .capabilities()
        .map_err(ctx("previous rights"))?;
        assert_eq!(capabilities[..capabilities.len() - 1], before[..]);
        assert!(capability_labels(&capabilities).contains("Zugriff entziehen"));
        for incomplete in [
            GrantPermissions {
                send_messages: false,
                configure: false,
                ..all
            },
            GrantPermissions {
                manage_devices: true,
                ..GrantPermissions::default()
            },
        ] {
            assert!(
                incomplete
                    .capabilities()
                    .is_err_and(|error| error.contains("--allow-manage-devices"))
            );
        }
        Ok(())
    }

    #[test]
    fn grant_until_revoked_works_only_while_the_device_is_an_owner() -> TestResult {
        use harw_node_listener::DeviceRecord;
        use harw_types::{NodeId, TenantId};

        let member = VerifiedUserMembership {
            user_id: "fixture".into(),
            tenant: TenantId::try_from_str("fixture").map_err(ctx("tenant"))?,
            device: DeviceId::try_from_str("phone").map_err(ctx("device"))?,
            node: NodeId::try_from_str("phone-node").map_err(ctx("node"))?,
            key_fingerprint: [1; 32],
            issued_revision: 1,
        };
        let timed = Timestamp::now()
            .checked_add(SignedDuration::from_secs(60))
            .map_err(ctx("timed grant"))?;
        let root = tempfile::tempdir().map_err(ctx("temporary registry"))?;
        let registry = DeviceRegistry::new(root.path());
        let check = |expires_at| require_permanent_owner(root.path(), &member, expires_at);
        assert!(check(UNTIL_REVOKED).is_err());
        registry
            .enroll(&DeviceRecord {
                node_id: member.node.clone(),
                device: member.device.clone(),
                tenant: member.tenant.clone(),
                tier: PermissionTier::Owner,
                revoked: false,
                label: "fixture".into(),
                approve_optin: false,
            })
            .map_err(ctx("enroll device"))?;
        // Rights that need approve keep their own check.
        check(UNTIL_REVOKED).map_err(ctx("owner without approve"))?;
        assert!(require_delegate_owner(root.path(), &member).is_err());
        registry
            .set_tier(&member.device, PermissionTier::Maintainer)
            .map_err(ctx("downgrade device"))?;
        assert!(check(UNTIL_REVOKED).is_err());
        check(timed).map_err(ctx("timed grant after downgrade"))?;
        registry
            .set_tier(&member.device, PermissionTier::Owner)
            .map_err(ctx("restore device tier"))?;
        check(UNTIL_REVOKED).map_err(ctx("restored owner"))?;
        registry
            .mark_revoked(&member.device)
            .map_err(ctx("revoke device"))?;
        assert!(check(UNTIL_REVOKED).is_err());
        Ok(())
    }

    #[test]
    fn the_end_follows_the_role_and_a_duration_becomes_one_absolute_time() -> TestResult {
        const HOUR: u32 = 3600;
        let now = Timestamp::from_second(1_000_000)
            .and_then(|now| now.checked_add(SignedDuration::from_millis(750)))
            .map_err(ctx("fixture time"))?;
        let choose = |term, tier, default, confirmed| {
            let rights = HostRights::default();
            chosen_action(now, SEND_MESSAGES, rights, term, tier, default, confirmed)
        };
        let (owner, device) = (PermissionTier::Owner, PermissionTier::Operator);

        for term in [ChosenTerm::At(now), ChosenTerm::For(HOUR)] {
            assert!(
                choose(term, owner, None, false).is_err_and(|error| error
                    .contains("bis zum Widerruf")
                    && error.contains("--for"))
            );
        }
        for term in [ChosenTerm::UntilRevoked, ChosenTerm::RoleDefault] {
            assert!(matches!(
                choose(term, owner, None, true),
                Ok(Action::OwnerUntilRevoked { .. })
            ));
        }

        let end = Timestamp::from_second(1_000_000 + i64::from(HOUR)).map_err(ctx("end"))?;
        for (term, default) in [
            (ChosenTerm::For(HOUR), None),
            (ChosenTerm::RoleDefault, Some(Term::Seconds(HOUR))),
        ] {
            assert!(matches!(
                choose(term, device, default, false),
                Ok(Action::Grant { expires_at, .. }) if expires_at == end
            ));
            // A moving end can never be confirmed.
            assert!(
                choose(term, device, default, true)
                    .is_err_and(|error| error.contains("Ohne Ablaufzeitpunkt"))
            );
        }
        for (term, default) in [
            (ChosenTerm::UntilRevoked, None),
            (ChosenTerm::RoleDefault, Some(Term::UntilRevoked)),
        ] {
            assert!(matches!(
                choose(term, device, default, true),
                Ok(Action::DeviceUntilRevoked {
                    role: PermissionTier::Operator,
                    ..
                })
            ));
        }
        assert!(choose(ChosenTerm::RoleDefault, device, None, false).is_err());

        let both = RequestedTerm {
            duration: Some(HOUR),
            until_revoked: true,
            ..RequestedTerm::default()
        };
        assert!(both.choose().is_err());
        for duration in [HOUR - 1, MAX_TERM_SECS + 1] {
            let term = RequestedTerm {
                duration: Some(duration),
                ..RequestedTerm::default()
            };
            assert!(term.choose().is_err());
        }
        Ok(())
    }

    #[test]
    fn a_permanent_device_grant_is_reviewed_for_its_exact_role() -> TestResult {
        let catalog = review_catalog()?;
        let payload = b"exact device-grant preview";
        let owner = Action::OwnerUntilRevoked {
            capabilities: SEND_MESSAGES,
            start: &[],
            answer: false,
            sessions: None,
        };
        let role = |role| Action::DeviceUntilRevoked {
            capabilities: SEND_MESSAGES,
            role,
        };
        let token = |action| review_token(payload, action, &catalog).map_err(ctx("review token"));
        let operator = role(PermissionTier::Operator);
        assert_eq!(operator.label(), "grant");
        assert_eq!(operator.expiry(), Some(UNTIL_REVOKED));
        operator
            .check_lifetime(Timestamp::now())
            .map_err(ctx("permanent device grant"))?;

        // The confirmation of an Owner grant keeps its earlier format.
        let legacy = serde_json::to_vec(&(
            "harw.personal-uia.coordinator-grant-review/v1",
            ContentDigest::of(payload),
            &catalog,
        ))
        .map_err(ctx("owner grant format"))?;
        assert_eq!(token(owner)?, ContentDigest::of(&legacy));
        assert_ne!(token(operator)?, token(owner)?);
        assert_ne!(token(operator)?, token(role(PermissionTier::Observer))?);
        Ok(())
    }

    #[test]
    fn the_confirm_command_names_exactly_the_previewed_grant() -> TestResult {
        use clap::Parser as _;

        let device = DeviceId::try_from_str("phone").map_err(ctx("device"))?;
        let expires_at = Timestamp::from_second(1_900_000_000).map_err(ctx("end"))?;
        let token = ContentDigest::of(b"token").to_string();
        let permissions = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            read_persona_revision: true,
            ..GrantPermissions::default()
        };
        let capabilities = permissions.capabilities().map_err(ctx("rights"))?;
        let timed = Action::Grant {
            expires_at,
            capabilities: &capabilities,
        };
        let command = |global: &GlobalArgs, action| {
            confirm_command(
                global,
                &device,
                Some("assistant"),
                permissions,
                action,
                &token,
            )
            .ok_or(crate::test_support::TestError::Missing("confirm command"))
        };
        let shown = command(&GlobalArgs::default(), timed)?;
        assert_eq!(
            shown,
            format!(
                "harw uia grant-personal --device phone --instance assistant --read-conversation \
                 --send-messages --read-persona-revision --expires-at {expires_at} --confirm {token}"
            )
        );
        crate::cli::Cli::try_parse_from(shown.split(' ')).map_err(ctx("shown command"))?;

        let permanent = Action::DeviceUntilRevoked {
            capabilities: &capabilities,
            role: PermissionTier::Operator,
        };
        let quoted = GlobalArgs {
            home: Some("/tmp/it's here".into()),
            profile: Some("work".into()),
            ..GlobalArgs::default()
        };
        let shown = command(&quoted, permanent)?;
        assert!(shown.starts_with("harw --home '/tmp/it'\\''s here' --profile 'work' uia "));
        assert!(shown.contains(" --until-revoked --confirm "));
        assert!(!shown.contains("--expires-at"));
        let broken = GlobalArgs {
            profile: Some("two\nlines".into()),
            ..GlobalArgs::default()
        };
        assert!(command(&broken, timed).is_err());

        let all = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            observe_activity: true,
            delegate_tasks: true,
            read_persona_revision: true,
            configure: true,
            manage_lifecycle: true,
            manage_devices: true,
            cancel_tasks: true,
            steer_tasks: true,
            answer_approvals: true,
        };
        assert_eq!(all.flags().len(), 11);
        assert!(GrantPermissions::default().flags().is_empty());

        let start = [WorkStart {
            name: "notes".into(),
            path: "/srv/it's/notes".into(),
        }];
        let shown = command(
            &GlobalArgs::default(),
            Action::OwnerUntilRevoked {
                capabilities: &capabilities,
                start: &start,
                answer: false,
                sessions: None,
            },
        )?;
        assert!(shown.contains(" --allow-start-tasks '/srv/it'\\''s/notes' --until-revoked "));
        Ok(())
    }

    #[test]
    fn reviewed_rights_are_complete_sets_the_local_command_can_express() -> TestResult {
        use AssistantCapability::{
            Configure, DelegateTasks, Discover, ManageDevices, ManageMemory, ObserveActivity,
            ReadConversation, ReadPersonaRevision, SendMessage,
        };

        for (rights, stored) in [
            (&[Discover][..], &[Discover][..]),
            (
                &[Discover, ReadConversation, SendMessage, Configure][..],
                &[Discover, ReadConversation, SendMessage, Configure][..],
            ),
            // The stored order differs from the wire order.
            (
                &[
                    Configure,
                    SendMessage,
                    ReadPersonaRevision,
                    ReadConversation,
                    Discover,
                ][..],
                &[
                    Discover,
                    ReadConversation,
                    SendMessage,
                    ReadPersonaRevision,
                    Configure,
                ][..],
            ),
        ] {
            assert_eq!(
                normalized_permissions(rights).map_err(ctx("complete rights"))?,
                stored
            );
        }
        for refused in [
            &[][..],
            &[ReadConversation],
            &[Discover, SendMessage],
            &[Discover, Discover],
            &[Discover, ObserveActivity, DelegateTasks],
            &[Discover, ManageMemory],
            &[Discover, ReadConversation, SendMessage, ManageDevices],
            // The simple mode never grants a right over work.
            &[
                Discover,
                ReadConversation,
                SendMessage,
                ObserveActivity,
                AssistantCapability::CancelTasks,
            ],
        ] {
            assert!(normalized_permissions(refused).is_err());
        }
        Ok(())
    }

    #[test]
    fn permanent_preview_names_its_lifetime_and_the_exact_revocation() -> TestResult {
        use harw_protocol::uia::AssistantModelChoice;
        use harw_session_host::uia_catalog::{PersonalUiaDeviceChoices, PersonalUiaProfilePolicy};

        let fixed = review_catalog()?;
        let mut selectable = fixed.clone();
        selectable.profile_policy = Some(PersonalUiaProfilePolicy {
            owner_device: DeviceId::try_from_str("phone").map_err(ctx("owner device"))?,
            membership_revision: 1,
            destinations: [("fixture-provider".to_owned(), ContentDigest::of(b"node"))].into(),
            device_choices: Some(PersonalUiaDeviceChoices {
                approved_revision: NonZeroU64::MIN,
                approved: vec![AssistantModelChoice {
                    provider: "fixture-provider".to_owned(),
                    model: "fixture-model".to_owned(),
                    effort: None,
                }],
                selected: 0,
            }),
        });
        let mut following = selectable.clone();
        if let Some(policy) = &mut following.profile_policy {
            policy.device_choices = None;
        }
        let timed = Timestamp::now()
            .checked_add(SignedDuration::from_secs(60))
            .map_err(ctx("timed grant"))?;
        let text = |action: &'static str,
                    expiry,
                    capabilities: &[AssistantCapability],
                    reviewed_catalog: Option<&PersonalUiaRecord>| {
            Report {
                version: 1,
                state: "preview",
                action,
                profile: "profile",
                node: "coordinator",
                instance_id: "assistant",
                device: "phone",
                membership_revision: 1,
                expected_grant_revision: Some(NonZeroU64::MIN),
                previous_grant_revoked: Some(false),
                grant_revision: None,
                term: GrantTerm::new(expiry),
                capabilities,
                work_start: &[],
                answer_approvals: false,
                session_access: None,
                delegation_scope: None,
                confirmation: Some("review-token"),
                previous_capabilities: None,
                reviewed_catalog,
                role: None,
                confirm_command: None,
            }
            .text()
        };
        let revocation = "harw uia revoke-personal --device phone --instance assistant";
        let menu = "geänderte Modellauswahl";
        let view_only = "Ohne bestätigte Modellauswahl";
        let configure = GrantPermissions {
            read_conversation: true,
            send_messages: true,
            configure: true,
            ..GrantPermissions::default()
        }
        .capabilities()
        .map_err(ctx("model choice"))?;

        let chat = text("grant", Some(UNTIL_REVOKED), SEND_MESSAGES, None);
        assert!(
            chat.contains("Gültigkeit: bis zum Widerruf\nAlle genannten Rechte bleiben gültig")
        );
        assert!(chat.contains(revocation));
        assert!(!chat.contains(menu));
        assert!(!chat.contains(view_only));
        assert!(chat.contains("kein Owner-Gerät mehr ist"));
        let settings = text("grant", Some(UNTIL_REVOKED), &configure, Some(&selectable));
        assert!(settings.contains(revocation));
        assert!(settings.contains(menu));
        assert!(!settings.contains(view_only));
        for record in [&fixed, &following] {
            let view = text("grant", Some(UNTIL_REVOKED), &configure, Some(record));
            assert!(view.contains(revocation));
            assert!(view.contains(view_only));
            assert!(view.contains("Es bleibt beim Pausieren und Fortsetzen erhalten"));
            assert!(!view.contains("nächsten Änderung der Konfiguration"));
            assert!(!view.contains(menu));
        }
        for other in [
            text("grant", Some(timed), &configure, Some(&fixed)),
            text("grant", Some(timed), &configure, Some(&selectable)),
            text("revoke", None, &[], None),
        ] {
            assert!(!other.contains("bis zum Widerruf"));
            assert!(!other.contains("bis du sie widerrufst"));
            assert!(!other.contains(revocation));
            assert!(!other.contains(menu));
            assert!(!other.contains(view_only));
        }
        Ok(())
    }

    #[test]
    fn coordinator_grant_review_binds_exact_catalog_and_preserves_simple_reviews() -> TestResult {
        use AssistantCapability::{Discover, ObserveActivity};

        let catalog = review_catalog()?;
        let mut revised = catalog.clone();
        revised.config_revision = catalog.config_revision.saturating_add(1);
        let mut changed_model = catalog.clone();
        if let Some(route) = &mut changed_model.model_route {
            route.model =
                harw_types::ModelId::try_from_str("revised-model").map_err(ctx("revised model"))?;
        }
        let mut changed_definition = catalog.clone();
        changed_definition.definition.digest = ContentDigest::of(b"revised definition");

        let payload = b"exact device-grant preview";
        let advanced = Action::Grant {
            capabilities: &[Discover, ObserveActivity],
            expires_at: Timestamp::UNIX_EPOCH,
        };
        let advanced_token =
            review_token(payload, advanced, &catalog).map_err(ctx("reviewed token"))?;
        let legacy = serde_json::to_vec(&(
            "harw.personal-uia.coordinator-grant-review/v1",
            ContentDigest::of(payload),
            &catalog,
        ))
        .map_err(ctx("prior coordinator grant format"))?;
        assert_eq!(advanced_token, ContentDigest::of(&legacy));
        let delegated = Action::Grant {
            capabilities: DELEGATE_TASKS,
            expires_at: Timestamp::UNIX_EPOCH,
        };
        let delegated_token =
            review_token(payload, delegated, &catalog).map_err(ctx("delegate token"))?;
        assert_ne!(advanced_token, delegated_token);
        for changed in [&revised, &changed_model, &changed_definition] {
            assert_ne!(
                delegated_token,
                review_token(payload, delegated, changed).map_err(ctx("changed delegate token"))?,
            );
            assert_ne!(
                advanced_token,
                review_token(payload, advanced, changed).map_err(ctx("changed token"))?,
            );
        }
        let discover = Action::Grant {
            capabilities: DISCOVER,
            expires_at: Timestamp::UNIX_EPOCH,
        };
        for action in [discover, Action::Revoke] {
            assert_eq!(
                review_token(payload, action, &revised).map_err(ctx("basic token"))?,
                ContentDigest::of(payload),
            );
        }
        Ok(())
    }

    #[test]
    fn activity_only_review_explains_replacement_and_keeps_json_shape() -> TestResult {
        use AssistantCapability::{Discover, ObserveActivity};

        let catalog = review_catalog()?;
        let mut report = Report {
            version: 1,
            state: "preview",
            action: "grant",
            profile: "profile",
            node: "coordinator",
            instance_id: "assistant",
            device: "phone",
            membership_revision: 1,
            expected_grant_revision: Some(NonZeroU64::MIN),
            previous_grant_revoked: Some(false),
            grant_revision: None,
            term: GrantTerm::new(None),
            capabilities: &[Discover, ObserveActivity],
            work_start: &[],
            answer_approvals: false,
            session_access: None,
            delegation_scope: None,
            confirmation: Some("review-token"),
            previous_capabilities: Some(SEND_MESSAGES),
            reviewed_catalog: Some(&catalog),
            role: None,
            confirm_command: None,
        };
        let review = report.text();
        assert_eq!(
            review.lines().next(),
            Some("Personal UIA · Ansicht, Lesen des Auftragsstatus freigeben"),
        );
        assert!(
            review.contains("Bisher gespeichert: Ansicht, Gesprächsverlauf, Nachrichtenversand")
        );
        assert!(review.contains("Die neue Gerätefreigabe ersetzt die bisherige vollständig."));
        assert!(review.contains("Konfigurationsrevision: 1"));
        assert!(review.contains("Aktuelle Modellroute: fixture-provider / fixture-model"));

        let json = serde_json::to_value(&report).map_err(ctx("review report"))?;
        assert_eq!(
            json["capabilities"],
            serde_json::json!(["discover", "observe_activity"])
        );
        assert!(json.get("previous_capabilities").is_none());
        assert!(json.get("reviewed_catalog").is_none());
        assert!(json.get("delegation_scope").is_none());
        assert!(json.get("answer_approvals").is_none());
        assert!(!review.contains("beantworten: erlaubt"));
        report.answer_approvals = true;
        assert!(report.text().contains("beantworten: erlaubt"));
        let json = serde_json::to_value(&report).map_err(ctx("answer review report"))?;
        assert_eq!(json["answer_approvals"], true);
        report.answer_approvals = false;

        let delegated = Action::Grant {
            capabilities: DELEGATE_TASKS,
            expires_at: Timestamp::UNIX_EPOCH,
        };
        report.capabilities = delegated.capabilities();
        report.delegation_scope = delegated.delegation_scope();
        assert!(report.text().contains(DELEGATION_SCOPE));
        let json = serde_json::to_value(&report).map_err(ctx("delegate review report"))?;
        assert_eq!(json["delegation_scope"], DELEGATION_SCOPE);
        assert_eq!(
            json["capabilities"],
            serde_json::json!([
                "discover",
                "read_conversation",
                "send_message",
                "observe_activity",
                "delegate_tasks"
            ])
        );
        report.delegation_scope = None;
        report.state = "applied";
        report.action = "revoke";
        report.capabilities = &[];
        report.previous_grant_revoked = Some(true);
        report.grant_revision = report.expected_grant_revision;
        report.confirmation = None;
        report.reviewed_catalog = None;
        assert!(report.text().contains("Freigabe war bereits widerrufen."));
        Ok(())
    }

    #[test]
    fn presentation_grant_expiry_is_explicit_and_chosen_by_the_owner() -> TestResult {
        let now = "2026-12-13T10:00:00Z"
            .parse::<Timestamp>()
            .map_err(ctx("fixture timestamp"))?;
        for hours in [1, 30 * 24, 366 * 24] {
            let later = now
                .checked_add(SignedDuration::from_hours(hours))
                .map_err(ctx("fixture expiry"))?;
            assert!(check_expiry(now, later).is_ok());
        }
        let too_long = now
            .checked_add(MAX_TIMED_GRANT)
            .and_then(|latest| latest.checked_add(SignedDuration::from_secs(1)))
            .map_err(ctx("fixture limit"))?;
        assert!(
            check_expiry(now, too_long).is_err_and(|error| error.to_string().contains("366 Tage"))
        );
        assert!(check_expiry(now, now).is_err());
        assert!(check_expiry(now, UNTIL_REVOKED).is_err());
        assert!(check_expiry(now, Timestamp::UNIX_EPOCH).is_err());
        assert_eq!(DISCOVER, &[AssistantCapability::Discover]);
        assert_eq!(
            READ_CONVERSATION,
            &[
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
            ]
        );
        Ok(())
    }
}
