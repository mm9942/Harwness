//! The personal conversation opened directly on this server.
//!
//! Off by default. The owner allows it once for the own OS user and one
//! assistant. It then stays allowed until it is withdrawn, without an end. The
//! permission names the Owner device it was given with and holds only while
//! that device, the profile and the key of this gateway stay the same.
//!
//! A missing file means off. A file which cannot be read safely is an error
//! and never means off. Nobody but the uid stored here is admitted, root
//! included. This file also holds the frames of the private socket, because
//! both ends belong to this program.
//!
//! Lock order: device policy, the lock here, membership. A change here never
//! takes the device policy lock.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs::{File, TryLockError},
    io::{self, Read as _},
    num::{NonZeroU16, NonZeroU64},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use clap::Subcommand;
use harw_config::UiLanguage;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_with_outcome,
};
use harw_node_listener::DeviceRegistry;
use harw_protocol::uia::{
    AssistantAvailability, AssistantInstanceId, AssistantInstanceKey, AssistantSubmitV2Outcome,
};
use harw_session_host::{
    HostError, LOCAL_OWNER_DEVICE_PREFIX, LocalOwnerAuthority, LocalOwnerProof,
    membership::VerifiedUserMembership,
    uia_grants::{AssistantMembershipGate as _, UNTIL_REVOKED},
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, DeviceId, ItemId, NodeId, TenantId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{net::UnixStream, time::Instant};
use zeroize::Zeroizing;

use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    output::Printer,
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, require_permanent_owner},
    personal_uia_provision::{
        INVALID_CONFIRMATION, STORAGE_ERROR, local_coordinator, open_private, private_child,
    },
    session_serve::STATE_DIR_NAME,
};

const FILE: &str = "personal-uia-local-access.json";
const LOCK: &str = "personal-uia-local-access.lock";
const HOST_LOCK: &str = "local-uia-host.lock";
const CLIENT_LOCK: &str = "local-uia-client.lock";
/// Private directory of the socket and of the records around it.
pub(crate) const DIRECTORY: &str = "local-uia";
pub(crate) const SOCKET: &str = "chat.sock";
const ORIGIN: &str = "origin.json";

const VERSION: u8 = 1;
const MAX_BYTES: u64 = 16 * 1024;
const MAX_ORIGIN_BYTES: u64 = 64 * 1024;
const MAX_ORIGINS: usize = 256;
const MAX_POLICY_BYTES: usize = 1024 * 1024;
/// A reader can open the old file just before it is replaced.
const READ_ATTEMPTS: u32 = 5;
/// Readers hold the lock only for one check, so they wait very briefly.
const SHARED_WAIT: (u32, Duration) = (4, Duration::from_millis(2));
const CHANGE_WAIT: (u32, Duration) = (40, Duration::from_millis(25));
const LEASE_WAIT: Duration = Duration::from_secs(5);

const REVIEW_DOMAIN: &str = "harw.personal-uia.local-access/v1";
const KEY_DOMAIN: &str = "harw.personal-uia.local-owner.key/v1";
const DEVICE_DOMAIN: &str = "harw.personal-uia.local-owner.device/v1";

/// One interface message with its catalog key and its English text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Text(&'static str, &'static str);

impl Text {
    pub(crate) fn show(self, language: UiLanguage) -> &'static str {
        tr_for(language, self.0, self.1)
    }

    pub(crate) fn with(self, language: UiLanguage, args: &[(&str, &str)]) -> String {
        tr_args_for(language, self.0, self.1, args)
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Text {}

/// Messages of the local conversation. No message contains an internal error.
pub(crate) mod text {
    use super::Text;

    pub(crate) const NONE: Text = Text(
        "personal.local_none",
        "Choose a server with --host, or allow the conversation on this server once with harw uia local-access enable.",
    );
    pub(crate) const OFF: Text = Text(
        "personal.local_off",
        "The conversation is not allowed on this server. Allow it once with harw uia local-access enable.",
    );
    pub(crate) const CHANGED: Text = Text(
        "personal.local_changed",
        "The local permission no longer holds. The user, the profile, the owner device or the gateway key has changed. Check harw uia local-access status and allow it again.",
    );
    pub(crate) const UNREADABLE: Text = Text(
        "personal.local_unreadable",
        "The local permission cannot be read safely, so the conversation stays closed here.",
    );
    pub(crate) const USER: Text = Text(
        "personal.local_user",
        "This Harwness directory belongs to another user. Run the command as that user.",
    );
    pub(crate) const PROFILE: Text = Text(
        "personal.local_profile",
        "The local permission belongs to another profile.",
    );
    pub(crate) const INSTANCE: Text = Text(
        "personal.local_instance",
        "The local permission belongs to another assistant.",
    );
    pub(crate) const NOT_MOUNTED: Text = Text(
        "personal.local_not_mounted",
        "The running gateway has not loaded this assistant. Restart the gateway.",
    );
    pub(crate) const GATEWAY: Text = Text(
        "personal.local_gateway",
        "A gateway is running but does not open the conversation on this server. Restart it with the current version. A second program never writes to the conversation.",
    );
    pub(crate) const WRITER: Text = Text(
        "personal.local_writer",
        "This conversation is written elsewhere and cannot be opened directly here.",
    );
    pub(crate) const BUSY: Text = Text(
        "personal.local_busy",
        "The conversation is in use in another window on this server. Close it there or try again shortly.",
    );
    pub(crate) const UNAVAILABLE: Text = Text(
        "personal.local_unavailable",
        "The conversation is not available on this server right now.",
    );
    pub(crate) const ENDED: Text = Text(
        "personal.local_ended",
        "The connection to the conversation has ended. Start the command again.",
    );
    pub(crate) const ONLY: Text = Text(
        "personal.local_only",
        "On this server you can read, send, check a receipt and see the status. Use --host for everything else.",
    );
    pub(crate) const PENDING: Text = Text(
        "personal.local_pending",
        "A message is unconfirmed. Check it with harw uia chat --local receipt. It is never sent again by itself.",
    );
    pub(crate) const HERE: Text = Text("personal.local_here", "This server");
    pub(crate) const UNSENDABLE: Text = Text(
        "personal.local_unsendable",
        "Nothing was sent. A message needs text without control characters and at most 4096 bytes.",
    );
    pub(crate) const HINT_OLDER: Text =
        Text("personal.local_hint_older", "Older messages: --before {id}");
    pub(crate) const HINT_SEND: Text = Text(
        "personal.local_hint_send",
        "To send on this basis: send --review {token}",
    );
    pub(crate) const HINT_REMOVE: Text = Text(
        "personal.local_hint_remove",
        "To stop tracking this message after checking the history: acknowledge --review {token}",
    );

    // Shared with the conversation opened through a remote server.
    pub(crate) const VIEW_CHANGED: Text = Text(
        "personal.changed",
        "The reviewed view changed. Reopen the selection or history.",
    );
    pub(crate) const UNCERTAIN_SEND: Text = Text(
        "personal.uncertain",
        "Delivery unconfirmed. Check the receipt and history. No automatic retry.",
    );
    pub(crate) const CONVERSATION: Text = Text("personal.conversation", "Conversation");
    pub(crate) const YOU: Text = Text("personal.you", "You");
    pub(crate) const EMPTY: Text = Text("personal.empty", "No visible messages yet.");
    pub(crate) const TRUNCATED: Text = Text("personal.truncated", "Truncated");
    pub(crate) const UNREAD: Text = Text("personal.unread", "{count} unread");
    pub(crate) const AVAILABLE: Text = Text("personal.available", "Available");
    pub(crate) const CONNECTING: Text = Text("personal.connecting", "Connecting");
    pub(crate) const OFFLINE: Text = Text("personal.offline", "Offline");
    pub(crate) const RECEIPT: Text = Text("personal.receipt", "Delivery receipt");
    pub(crate) const NO_RECEIPT: Text = Text(
        "personal.no_receipt",
        "No pending delivery on this device.",
    );
    pub(crate) const RECEIPT_PARTIAL: Text = Text(
        "personal.partial_receipt",
        "Message saved. The reply is still unconfirmed.",
    );
    pub(crate) const RECEIPT_FAILED: Text = Text(
        "personal.receipt_failed",
        "Receipt unavailable. Delivery is uncertain.",
    );
    pub(crate) const RECEIPT_REMOVED: Text =
        Text("personal.receipt_removed", "Receipt removed locally.");
    pub(crate) const COMPLETED: Text = Text("personal.completed", "Completed");
    pub(crate) const STOPPED: Text = Text(
        "uia_live.stopped",
        "Reply stopped. Running jobs continue.",
    );
    pub(crate) const WITHDRAWN: Text = Text(
        "uia_live.withdrawn",
        "Message withdrawn before it started.",
    );
    pub(crate) const QUEUE_FULL: Text = Text(
        "uia_live.queue_full",
        "The queue is full. The message was not accepted.",
    );
    pub(crate) const FAILED: Text = Text(
        "uia_live.failed",
        "No reply was saved. Check the history.",
    );

    pub(super) const PREVIEW: Text = Text(
        "personal.local_access_preview",
        "Allow user {uid} on this server to read and write in the conversation of {instance} (profile {profile}, owner device {device})? This has no end and holds until you withdraw it. Confirm with:",
    );
    pub(super) const ON: Text = Text(
        "personal.local_access_on",
        "The conversation of {instance} is allowed on this server for user {uid} (profile {profile}, owner device {device}).",
    );
    pub(super) const IS_OFF: Text = Text(
        "personal.local_access_off",
        "The conversation is not allowed on this server.",
    );
    pub(super) const RESERVED: Text = Text(
        "personal.local_access_reserved",
        "An enrolled device uses a name reserved for this server. Enroll it under another name first.",
    );
    pub(super) const UNCERTAIN: Text = Text(
        "personal.local_access_uncertain",
        "The change is visible, but it might not survive a power loss. Check harw uia local-access status.",
    );
}

fn unreadable() -> HostError {
    HostError::Storage("the local access policy is unreadable".into())
}

fn busy() -> HostError {
    HostError::Busy("the local access policy is busy".into())
}

fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// The Owner device the permission was given with.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    device: DeviceId,
    node: NodeId,
    key_fingerprint: [u8; 32],
    tenant: TenantId,
    user_id: String,
    issued_revision: u64,
}

impl Owner {
    fn new(member: &VerifiedUserMembership) -> Self {
        Self {
            device: member.device.clone(),
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            tenant: member.tenant.clone(),
            user_id: member.user_id.clone(),
            issued_revision: member.issued_revision,
        }
    }

    fn member(&self) -> VerifiedUserMembership {
        VerifiedUserMembership {
            user_id: self.user_id.clone(),
            tenant: self.tenant.clone(),
            device: self.device.clone(),
            node: self.node.clone(),
            key_fingerprint: self.key_fingerprint,
            issued_revision: self.issued_revision,
        }
    }
}

/// The one stored permission. There is no expiry on purpose.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u8,
    /// Grows with every change. A withdrawn record keeps it.
    revision: NonZeroU64,
    revoked: bool,
    uid: u32,
    profile: String,
    instance: AssistantInstanceKey,
    coordinator_node: NodeId,
    coordinator_key: [u8; 32],
    owner: Owner,
}

impl Policy {
    fn is_valid(&self) -> bool {
        self.version == VERSION
            && !self.profile.is_empty()
            && self.coordinator_key != [0; 32]
            && self.owner.key_fingerprint != [0; 32]
            && self.owner.issued_revision != 0
            && !self
                .owner
                .device
                .as_str()
                .starts_with(LOCAL_OWNER_DEVICE_PREFIX)
            && self.instance.scope.validate().is_ok()
            && self.instance.scope.issuer == self.coordinator_node
            && self.instance.scope.issuer_key_fingerprint == self.coordinator_key
            && self.instance.scope.tenant == self.owner.tenant
            && self.instance.scope.user_id == self.owner.user_id
    }

    /// Bound to the origin, not to the revision. Receipts therefore still
    /// match after the permission was withdrawn and given again.
    fn origin(&self, domain: &str) -> Result<ContentDigest, HostError> {
        let origin = serde_json::to_vec(&(
            domain,
            self.uid,
            &self.profile,
            &self.instance,
            &self.coordinator_node,
            self.coordinator_key,
        ));
        origin
            .map(|bytes| ContentDigest::of(&bytes))
            .map_err(|_| unreadable())
    }

    /// The synthetic member of this server. It is never enrolled.
    fn member(&self) -> Result<VerifiedUserMembership, HostError> {
        let name = self.origin(DEVICE_DOMAIN)?;
        let name = data_encoding::HEXLOWER.encode(&name.as_bytes()[..16]);
        Ok(VerifiedUserMembership {
            user_id: self.owner.user_id.clone(),
            tenant: self.owner.tenant.clone(),
            device: DeviceId::try_from_str(format!("{LOCAL_OWNER_DEVICE_PREFIX}{name}"))
                .map_err(|_| unreadable())?,
            node: self.coordinator_node.clone(),
            key_fingerprint: *self.origin(KEY_DOMAIN)?.as_bytes(),
            issued_revision: self.owner.issued_revision,
        })
    }

    fn same_permission(&self, other: &Self) -> bool {
        Self {
            revision: other.revision,
            ..self.clone()
        } == *other
    }

    fn describe(&self, language: UiLanguage, text: Text) -> String {
        text.with(
            language,
            &[
                ("instance", self.instance.instance_id.as_str()),
                ("profile", &self.profile),
                ("uid", &self.uid.to_string()),
                ("device", self.owner.device.as_str()),
            ],
        )
    }

    fn json(&self, state: &str) -> Value {
        json!({
            "version": 1,
            "state": state,
            "instance_id": self.instance.instance_id,
            "profile": self.profile,
            "uid": self.uid,
            "owner_device": self.owner.device,
        })
    }
}

/// `None` for a missing file. Everything else which is not a complete private
/// file is an error.
pub(crate) fn read_private(dir: &File, name: &str, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let path = Path::new(name);
    for _ in 0..READ_ATTEMPTS {
        let file = match open_beneath(dir.as_fd(), path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        (&file).take(limit + 1).read_to_end(&mut bytes)?;
        match file.metadata()?.nlink() {
            // Replaced while it was read.
            0 => continue,
            1 if bytes.len() as u64 <= limit => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        if same_file_at(dir.as_fd(), path, &file)? {
            return Ok(Some(bytes));
        }
    }
    Err(io::ErrorKind::WouldBlock.into())
}

/// Replace a private file at once. `false` means that the new content is
/// visible, but might not survive a power loss.
pub(crate) fn write_private(dir: &File, name: &str, value: &impl Serialize) -> io::Result<bool> {
    let bytes = serde_json::to_vec(value)?;
    let outcome = write_atomic_at_with_outcome(
        dir.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    )?;
    Ok(matches!(outcome, AtomicWriteOutcome::Committed))
}

fn read(dir: &File) -> Result<Option<Policy>, HostError> {
    let Some(bytes) = read_private(dir, FILE, MAX_BYTES).map_err(|_| unreadable())? else {
        return Ok(None);
    };
    serde_json::from_slice::<Policy>(&bytes)
        .ok()
        .filter(Policy::is_valid)
        .map(Some)
        .ok_or_else(unreadable)
}

fn open_lock(dir: &File, name: &str, create: bool) -> io::Result<File> {
    let file = open_beneath(
        dir.as_fd(),
        Path::new(name),
        OpenMode {
            create,
            mode: 0o600,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(file)
}

/// Exclude every reader for one change.
fn lock_change(dir: &File) -> Result<File, HostError> {
    let file = open_lock(dir, LOCK, true).map_err(|_| unreadable())?;
    wait_for(CHANGE_WAIT, || file.try_lock())?;
    Ok(file)
}

/// Exclude changes for one effect. The lock exists since the first change.
fn lock_current(dir: &File) -> Result<File, HostError> {
    let file = open_lock(dir, LOCK, false).map_err(|_| unreadable())?;
    wait_for(SHARED_WAIT, || file.try_lock_shared())?;
    Ok(file)
}

fn wait_for(
    (attempts, pause): (u32, Duration),
    mut attempt: impl FnMut() -> Result<(), TryLockError>,
) -> Result<(), HostError> {
    for _ in 0..attempts {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(pause),
            Err(TryLockError::Error(_)) => return Err(unreadable()),
        }
    }
    Err(busy())
}

/// Read only after a refusal, to tell an unreadable registry from a device
/// which lost its role. It never admits anything.
fn registry_readable(remote_dir: &Path) -> bool {
    DeviceRegistry::new(remote_dir)
        .scan_bounded(MAX_POLICY_BYTES)
        .is_ok_and(|scan| scan.rejected.is_empty())
}

/// Run `effect` while the enrolled device is a member with the Owner role.
fn with_current_owner(
    remote_dir: &Path,
    registry: &Registry,
    owner: &VerifiedUserMembership,
    effect: &mut dyn FnMut() -> Result<(), HostError>,
) -> Result<(), HostError> {
    let result = registry.with_current_member(owner, &mut || {
        require_permanent_owner(remote_dir, owner, UNTIL_REVOKED)?;
        effect()
    });
    match result {
        Err(HostError::Revoked) if !registry_readable(remote_dir) => Err(HostError::Storage(
            "the device registry is unavailable".into(),
        )),
        result => result,
    }
}

/// Why a stored permission does not hold any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    User,
    Profile,
    GatewayKey,
    OwnerDevice,
}

/// The permission as verified a moment ago.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Verified {
    pub(crate) proof: LocalOwnerProof,
    pub(crate) revision: NonZeroU64,
    /// The enrolled Owner device the permission stands on.
    pub(crate) owner: VerifiedUserMembership,
}

/// Reader of the permission for one profile and one gateway key.
#[derive(Clone)]
pub(crate) struct LocalAccess {
    remote_dir: PathBuf,
    profile: String,
    registry: Arc<Registry>,
    coordinator: (NodeId, [u8; 32]),
}

impl LocalAccess {
    pub(crate) fn new(
        remote_dir: &Path,
        profile: &str,
        registry: Arc<Registry>,
        coordinator: (NodeId, [u8; 32]),
    ) -> Self {
        Self {
            remote_dir: remote_dir.to_owned(),
            profile: profile.to_owned(),
            registry,
            coordinator,
        }
    }

    /// What a client can read before it reaches a gateway. The gateway key is
    /// taken from the permission itself, so whoever opens the conversation
    /// still has to compare it with the real one. `None` means off.
    pub(crate) fn stored(remote_dir: &Path, profile: &str) -> Result<Option<Self>, HostError> {
        let dir = match open_private(remote_dir) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unreadable()),
        };
        let Some(policy) = read(&dir)?.filter(|policy| !policy.revoked) else {
            return Ok(None);
        };
        let registry = Registry::open(remote_dir.to_owned()).map_err(|_| unreadable())?;
        Ok(Some(Self::new(
            remote_dir,
            profile,
            Arc::new(registry),
            (policy.coordinator_node, policy.coordinator_key),
        )))
    }

    pub(crate) fn profile(&self) -> &str {
        &self.profile
    }

    pub(crate) fn remote_dir(&self) -> &Path {
        &self.remote_dir
    }

    fn mismatch(&self, policy: &Policy) -> Option<Reason> {
        if policy.uid != effective_uid() {
            Some(Reason::User)
        } else if policy.profile != self.profile {
            Some(Reason::Profile)
        } else if (&policy.coordinator_node, &policy.coordinator_key)
            != (&self.coordinator.0, &self.coordinator.1)
        {
            Some(Reason::GatewayKey)
        } else {
            None
        }
    }

    /// Run `effect` while the anchored device is a member with the Owner role.
    fn with_owner(
        &self,
        policy: &Policy,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if self.mismatch(policy).is_some() {
            return Err(HostError::Revoked);
        }
        with_current_owner(
            &self.remote_dir,
            &self.registry,
            &policy.owner.member(),
            effect,
        )
    }

    /// Read the permission and check every fact it stands on. `None` means
    /// off, `Revoked` that it does not hold any more.
    ///
    /// Blocking, so call it on a blocking thread.
    pub(crate) fn verified(&self) -> Result<Option<Verified>, HostError> {
        // Opening checks that both belong to the effective user.
        let dir = open_private(&self.remote_dir).map_err(|_| unreadable())?;
        let Some(policy) = read(&dir)?.filter(|policy| !policy.revoked) else {
            return Ok(None);
        };
        self.with_owner(&policy, &mut || Ok(()))?;
        Ok(Some(Verified {
            proof: LocalOwnerProof {
                uid: policy.uid,
                instance: policy.instance.clone(),
                member: policy.member()?,
            },
            revision: policy.revision,
            owner: policy.owner.member(),
        }))
    }

    /// Run `effect` while exactly this permission holds. The locks are only
    /// tried for a moment, so a delivery never waits for a change.
    pub(crate) fn while_current(
        &self,
        instance: &AssistantInstanceKey,
        revision: NonZeroU64,
        member: &VerifiedUserMembership,
        effect: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let dir = open_private(&self.remote_dir).map_err(|_| unreadable())?;
        let _current = lock_current(&dir)?;
        let policy = read(&dir)?
            .filter(|policy| !policy.revoked && policy.revision == revision)
            .ok_or(HostError::Revoked)?;
        if policy.instance != *instance || policy.member()? != *member {
            return Err(HostError::Revoked);
        }
        self.with_owner(&policy, effect)
    }
}

impl LocalOwnerAuthority for LocalAccess {
    fn current(&self) -> Result<Option<LocalOwnerProof>, HostError> {
        Ok(self.verified()?.map(|verified| verified.proof))
    }
}

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Erlaubt dem eigenen Benutzer dieses Servers einmalig, das Gespräch direkt hier
    /// zu öffnen. Gilt ohne Ablauf bis zum Widerruf. Ohne --confirm nur eine Vorschau.
    Enable {
        /// Eigenes Owner-Gerät, an das die Erlaubnis gebunden wird.
        #[arg(long, value_name = "DEVICE")]
        device: String,
        /// Persönliche UIA, deren Gespräch hier geöffnet werden darf.
        #[arg(long, value_name = "INSTANCE")]
        instance: String,
        /// Exakte Bestätigung aus der Vorschau.
        #[arg(long, value_name = "TOKEN")]
        confirm: Option<String>,
    },
    /// Zeigt, ob das Gespräch hier geöffnet werden darf und ob die Erlaubnis noch gilt.
    Status,
    /// Widerruft die Erlaubnis sofort. Geht auch ohne das Owner-Gerät und die UIA.
    Disable,
}

/// The change one confirmation is bound to.
struct Request<'a> {
    remote_dir: &'a Path,
    profile: &'a str,
    instance: &'a AssistantInstanceKey,
    coordinator: (NodeId, [u8; 32]),
    owner: &'a VerifiedUserMembership,
    registry: &'a Registry,
}

enum Change {
    Preview { policy: Policy, token: String },
    Unchanged(Policy),
    Applied(Policy),
}

/// A refused change. Nothing was written, except for `Uncertain`.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// The confirmation belongs to another state.
    Token,
    Reserved,
    /// The device lost its membership or its Owner role.
    Owner,
    Busy,
    Unreadable,
    Uncertain,
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Self {
        match error {
            HostError::Revoked => Self::Owner,
            HostError::Busy(_) => Self::Busy,
            _ => Self::Unreadable,
        }
    }
}

impl Failure {
    fn show(self, language: UiLanguage) -> String {
        match self {
            Self::Token => INVALID_CONFIRMATION,
            Self::Reserved => text::RESERVED.show(language),
            Self::Owner => text::CHANGED.show(language),
            Self::Busy => text::BUSY.show(language),
            Self::Unreadable => text::UNREADABLE.show(language),
            Self::Uncertain => text::UNCERTAIN.show(language),
        }
        .to_owned()
    }
}

impl Request<'_> {
    fn next(&self, before: Option<&Policy>) -> Result<Policy, Failure> {
        let revision = match before {
            None => Some(NonZeroU64::MIN),
            Some(before) => before.revision.checked_add(1),
        };
        let next = Policy {
            version: VERSION,
            revision: revision.ok_or(Failure::Unreadable)?,
            revoked: false,
            uid: effective_uid(),
            profile: self.profile.to_owned(),
            instance: self.instance.clone(),
            coordinator_node: self.coordinator.0.clone(),
            coordinator_key: self.coordinator.1,
            owner: Owner::new(self.owner),
        };
        if !next.is_valid() {
            return Err(Failure::Unreadable);
        }
        Ok(next)
    }

    /// Local names must stay distinct from every enrolled device.
    fn require_free_name(&self) -> Result<(), Failure> {
        let scan = DeviceRegistry::new(self.remote_dir)
            .scan_bounded(MAX_POLICY_BYTES)
            .map_err(|_| Failure::Unreadable)?;
        if !scan.rejected.is_empty() {
            return Err(Failure::Unreadable);
        }
        if scan
            .known()
            .any(|row| row.device.as_str().starts_with(LOCAL_OWNER_DEVICE_PREFIX))
        {
            return Err(Failure::Reserved);
        }
        Ok(())
    }

    fn apply(&self, confirm: Option<&str>) -> Result<Change, Failure> {
        let dir = open_private(self.remote_dir).map_err(|_| Failure::Unreadable)?;
        self.require_free_name()?;
        with_current_owner(self.remote_dir, self.registry, self.owner, &mut || Ok(()))?;
        let _change = confirm.map(|_| lock_change(&dir)).transpose()?;
        let before = read(&dir)?;
        let next = self.next(before.as_ref())?;
        if let Some(before) = before.as_ref().filter(|before| next.same_permission(before)) {
            return Ok(Change::Unchanged(before.clone()));
        }
        let token = review(&dir, &next, before.as_ref().map(|before| before.revision))?;
        match confirm {
            None => {
                return Ok(Change::Preview {
                    policy: next,
                    token,
                });
            }
            Some(confirm) if confirm != token => return Err(Failure::Token),
            Some(_) => {}
        }
        let mut durable = true;
        with_current_owner(self.remote_dir, self.registry, self.owner, &mut || {
            durable = write_private(&dir, FILE, &next).map_err(|_| unreadable())?;
            Ok(())
        })?;
        if durable {
            Ok(Change::Applied(next))
        } else {
            Err(Failure::Uncertain)
        }
    }
}

/// Covers the whole record, the directory and the state before the change.
fn review(dir: &File, next: &Policy, previous: Option<NonZeroU64>) -> Result<String, Failure> {
    let place = dir.metadata().map_err(|_| Failure::Unreadable)?;
    serde_json::to_vec(&(REVIEW_DOMAIN, next, place.dev(), place.ino(), previous))
        .map(|bytes| ContentDigest::of(&bytes).to_string())
        .map_err(|_| Failure::Unreadable)
}

/// Needs only the file itself, so it also works when the device, the
/// assistant or the gateway key are gone.
fn withdraw(remote_dir: &Path) -> Result<(), Failure> {
    let dir = match open_private(remote_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Failure::Unreadable),
    };
    if read(&dir)?.is_none_or(|policy| policy.revoked) {
        return Ok(());
    }
    let _change = lock_change(&dir)?;
    let Some(mut policy) = read(&dir)?.filter(|policy| !policy.revoked) else {
        return Ok(());
    };
    policy.revoked = true;
    policy.revision = policy.revision.checked_add(1).ok_or(Failure::Unreadable)?;
    match write_private(&dir, FILE, &policy) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Failure::Uncertain),
        Err(_) => Err(Failure::Unreadable),
    }
}

/// The directory of the gateway state for one profile.
pub(crate) fn remote_dir(home: &Path, profile: &str) -> Result<PathBuf, String> {
    let profile =
        harw_home::profile_dir(home, profile).map_err(|_| "Aktives Profil nicht verfügbar.")?;
    Ok(profile.join(STATE_DIR_NAME).join("remote"))
}

/// Whether the home belongs to the effective user. Root gets no exception.
pub(crate) fn own_home(home: &Path) -> bool {
    home.metadata()
        .is_ok_and(|home| home.uid() == effective_uid())
}

pub(crate) fn run(global: &GlobalArgs, args: Args) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let language = crate::onboarding::setup_language(&home)?;
    if !own_home(&home) {
        return Err(text::USER.show(language).into());
    }
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_ref()
        .is_some_and(|expected| expected != &profile)
    {
        return Err(text::PROFILE.show(language).into());
    }
    let remote_dir = remote_dir(&home, &profile)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let (shown, value) = match args.operation {
        Operation::Enable {
            device,
            instance,
            confirm,
        } => {
            let device = DeviceId::try_from_str(&device).map_err(|_| "Ungültige Geräte-ID.")?;
            let target = runtime.block_on(Target::open(&home, &device, Some(&instance)))?;
            enable(global, language, &target, confirm.as_deref())?
        }
        Operation::Status => runtime.block_on(status(&home, &remote_dir, &profile, language))?,
        Operation::Disable => {
            withdraw(&remote_dir).map_err(|failure| failure.show(language))?;
            (
                text::IS_OFF.show(language).to_owned(),
                json!({"version": 1, "state": "off"}),
            )
        }
    };
    Printer::new(global.output()).value(&shown, value)
}

fn enable(
    global: &GlobalArgs,
    language: UiLanguage,
    target: &Target,
    confirm: Option<&str>,
) -> Result<(String, Value), String> {
    require_local_writer(target).map_err(|_| text::WRITER.show(language))?;
    let record = target.record();
    let registry = Registry::open(target.remote_dir().to_owned())?;
    let change = Request {
        remote_dir: target.remote_dir(),
        profile: target.profile_name(),
        instance: &record.instance,
        coordinator: (record.coordinator_node.clone(), record.coordinator_key),
        owner: target.member(),
        registry: &registry,
    }
    .apply(confirm)
    .map_err(|failure| failure.show(language))?;
    Ok(match change {
        Change::Preview { policy, token } => {
            let command = confirm_command(global, &policy, &token).ok_or(STORAGE_ERROR)?;
            let mut value = policy.json("preview");
            value["confirmation"] = json!(token);
            value["confirm_command"] = json!(command);
            let shown = policy.describe(language, text::PREVIEW);
            (format!("{shown}\n{command}"), value)
        }
        Change::Unchanged(policy) | Change::Applied(policy) => {
            (policy.describe(language, text::ON), policy.json("on"))
        }
    })
}

/// The real key of this gateway. `None` while it cannot be read.
pub(crate) async fn gateway_key(home: &Path, profile: &str) -> Option<(NodeId, [u8; 32])> {
    let layers = harw_home::profile_dir(home, profile).ok()?;
    let config = harw_config::discover_config(&[home.to_path_buf(), layers]).ok()?;
    local_coordinator(&config).await.ok()
}

async fn status(
    home: &Path,
    remote_dir: &Path,
    profile: &str,
    language: UiLanguage,
) -> Result<(String, Value), String> {
    let off = || {
        (
            text::IS_OFF.show(language).to_owned(),
            json!({"version": 1, "state": "off"}),
        )
    };
    let broken = |reason: &str| {
        (
            text::UNREADABLE.show(language).to_owned(),
            json!({"version": 1, "state": "unreadable", "reason": reason}),
        )
    };
    let dir = match open_private(remote_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(off()),
        Err(_) => return Ok(broken("directory")),
    };
    let policy = match read(&dir) {
        Ok(policy) => policy.filter(|policy| !policy.revoked),
        Err(_) => return Ok(broken("permission")),
    };
    let Some(policy) = policy else {
        return Ok(off());
    };
    // Without the real key nobody can say whether the permission holds.
    let Some(coordinator) = gateway_key(home, profile).await else {
        return Ok(broken("gateway_key"));
    };
    let access = LocalAccess::new(
        remote_dir,
        profile,
        Arc::new(Registry::open(remote_dir.to_owned())?),
        coordinator,
    );
    let reason = match access.mismatch(&policy) {
        Some(reason) => Some(reason),
        None => match access.with_owner(&policy, &mut || Ok(())) {
            Ok(()) => None,
            Err(HostError::Revoked) => Some(Reason::OwnerDevice),
            Err(_) => return Ok(broken("owner_device")),
        },
    };
    Ok(match reason {
        None => (policy.describe(language, text::ON), policy.json("on")),
        Some(reason) => {
            let mut value = policy.json("invalid");
            value["reason"] = json!(reason);
            (text::CHANGED.show(language).to_owned(), value)
        }
    })
}

/// One word for a POSIX shell.
fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The complete command which confirms exactly this preview. `None` when a
/// value does not fit on one line, never a wrong command.
fn confirm_command(global: &GlobalArgs, policy: &Policy, token: &str) -> Option<String> {
    let mut words = vec!["harw".to_owned()];
    if let Some(home) = &global.home {
        words.extend(["--home".to_owned(), shell_word(home.to_str()?)]);
    }
    if let Some(profile) = &global.profile {
        words.extend(["--profile".to_owned(), shell_word(profile)]);
    }
    words.extend(["uia", "local-access", "enable", "--device"].map(str::to_owned));
    words.push(shell_word(policy.owner.device.as_str()));
    words.push("--instance".to_owned());
    words.push(shell_word(policy.instance.instance_id.as_str()));
    words.extend(["--confirm".to_owned(), token.to_owned()]);
    let command = words.join(" ");
    (!command.chars().any(char::is_control)).then_some(command)
}

/// Held by the process which hosts the conversation, from before it opens the
/// host until it ends. Released on drop.
pub(crate) struct GatewayLease(#[allow(dead_code, reason = "holds the lock")] File);

/// Held by one direct client for its whole run. Released on drop.
pub(crate) struct ClientLease(#[allow(dead_code, reason = "holds the lock")] File);

/// Take a private lock file without waiting. `None` while it is held.
pub(crate) fn try_lock(dir: &File, name: &str) -> io::Result<Option<File>> {
    let file = open_lock(dir, name, true)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn try_lease(remote_dir: &Path, name: &str) -> Result<Option<File>, HostError> {
    open_private(remote_dir)
        .and_then(|dir| try_lock(&dir, name))
        .map_err(|_| HostError::Storage("a local conversation lock is unusable".into()))
}

/// Never waits. `None` while another process hosts the conversation.
pub(crate) fn try_claim_host(remote_dir: &Path) -> Result<Option<GatewayLease>, HostError> {
    Ok(try_lease(remote_dir, HOST_LOCK)?.map(GatewayLease))
}

/// Never waits. `None` while another direct client runs.
pub(crate) fn try_claim_client(remote_dir: &Path) -> Result<Option<ClientLease>, HostError> {
    Ok(try_lease(remote_dir, CLIENT_LOCK)?.map(ClientLease))
}

/// Taken by the gateway before it opens its host. A direct client holds the
/// lock only while it opens. Without the lease the gateway runs as before,
/// but offers no local conversation.
pub(crate) async fn claim_gateway(remote_dir: &Path) -> Option<GatewayLease> {
    let deadline = Instant::now() + LEASE_WAIT;
    loop {
        match try_claim_host(remote_dir) {
            Ok(Some(lease)) => return Some(lease),
            Ok(None) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(None) | Err(_) => {
                tracing::warn!("Local Personal UIA access is unavailable for this gateway run");
                return None;
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Origins {
    version: u8,
    /// Canonical message IDs, oldest first. No text.
    ids: Vec<String>,
}

static ORIGINS: Mutex<()> = Mutex::new(());

fn read_origins(dir: &File) -> io::Result<Origins> {
    let empty = Origins {
        version: VERSION,
        ids: Vec::new(),
    };
    let Some(bytes) = read_private(dir, ORIGIN, MAX_ORIGIN_BYTES)? else {
        return Ok(empty);
    };
    serde_json::from_slice::<Origins>(&bytes)
        .ok()
        .filter(|origins| origins.version == VERSION && origins.ids.len() <= MAX_ORIGINS)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// Remember that a message was written on this server, before it is sent.
pub(crate) fn remember_origin(remote_dir: &Path, id: &ItemId) -> io::Result<()> {
    let _one = ORIGINS.lock().map_err(|_| io::ErrorKind::Other)?;
    let dir = private_child(&open_private(remote_dir)?, DIRECTORY)?;
    let mut origins = read_origins(&dir)?;
    if origins.ids.iter().any(|known| known == id.as_str()) {
        return Ok(());
    }
    origins.ids.push(id.as_str().to_owned());
    let surplus = origins.ids.len().saturating_sub(MAX_ORIGINS);
    origins.ids.drain(..surplus);
    write_private(&dir, ORIGIN, &origins).map(|_| ())
}

/// Messages known to come from this server. A missing entry only means that
/// the origin is unknown.
pub(crate) fn known_origins(remote_dir: &Path) -> HashSet<String> {
    open_private(&remote_dir.join(DIRECTORY))
        .and_then(|dir| read_origins(&dir))
        .map(|origins| origins.ids.into_iter().collect())
        .unwrap_or_default()
}

/// Largest request: one message of 4 KiB with every character escaped.
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const WIRE_VERSION: u8 = 1;

/// Everything a local client can ask for. The user is known from the socket.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LocalRequest {
    /// Exactly once and first.
    Open {
        version: u8,
        profile: String,
        instance: AssistantInstanceId,
    },
    Status {},
    History {
        /// A number from an earlier page of this connection.
        before: Option<u64>,
        limit: NonZeroU16,
    },
    Submit {
        /// The number of the newest page of this connection.
        proof: u64,
        request_id: String,
        text: String,
    },
    Receipt {
        request_id: String,
        config_revision: NonZeroU64,
    },
}

/// Fixed refusals. No reply explains an internal error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Refusal {
    Off,
    Changed,
    WrongProfile,
    WrongInstance,
    NotMounted,
    Busy,
    Unavailable,
}

impl Refusal {
    pub(crate) fn text(self) -> Text {
        match self {
            Self::Off => text::OFF,
            Self::Changed => text::CHANGED,
            Self::WrongProfile => text::PROFILE,
            Self::WrongInstance => text::INSTANCE,
            Self::NotMounted => text::NOT_MOUNTED,
            Self::Busy => text::BUSY,
            Self::Unavailable => text::UNAVAILABLE,
        }
    }
}

/// The result of reading the permission as a refusal.
impl From<&HostError> for Refusal {
    fn from(error: &HostError) -> Self {
        match error {
            HostError::Revoked | HostError::NotFound => Self::Changed,
            HostError::Busy(_) => Self::Busy,
            _ => Self::Unavailable,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    LocalDevice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LocalRole {
    User,
    Assistant,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalRow {
    pub(crate) id: ItemId,
    pub(crate) role: LocalRole,
    pub(crate) text: String,
    pub(crate) truncated: bool,
    pub(crate) recorded_at: jiff::Timestamp,
    /// Absent when the origin is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<Origin>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalStatus {
    pub(crate) display_name: String,
    pub(crate) availability: AssistantAvailability,
    pub(crate) config_revision: NonZeroU64,
    /// Absent when unknown, never a made-up zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unread_count: Option<u32>,
}

/// The durable state of one message, as version 2 of the receipt knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LocalReceipt {
    /// Nothing durable was found. The message may still arrive.
    Unknown,
    /// The message is stored, its reply is not confirmed.
    Stored,
    Completed,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LocalReply {
    Refused {
        code: Refusal,
    },
    Opened {
        version: u8,
    },
    Status {
        status: LocalStatus,
    },
    History {
        status: LocalStatus,
        rows: Vec<LocalRow>,
        /// Number for the page before this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
        /// Number for one message. Only on the newest page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proof: Option<u64>,
    },
    Submitted {
        outcome: AssistantSubmitV2Outcome,
    },
    /// The message may or may not have been stored.
    Uncertain {},
    Receipt {
        status: LocalReceipt,
        origin: Origin,
    },
}

/// One end of the private socket. A frame is its length in four bytes and
/// then JSON. The length is checked before memory is taken for it.
pub(crate) struct Wire(UnixStream);

impl Wire {
    pub(crate) fn new(stream: UnixStream) -> Self {
        Self(stream)
    }

    pub(crate) fn stream(&self) -> &UnixStream {
        &self.0
    }

    /// The next request. `None` when the client has closed the connection.
    pub(crate) async fn request(&self) -> io::Result<Option<LocalRequest>> {
        self.receive(MAX_REQUEST_BYTES).await
    }

    /// The next reply. `None` when the host has closed the connection.
    pub(crate) async fn reply(&self) -> io::Result<Option<LocalReply>> {
        self.receive(MAX_REPLY_BYTES).await
    }

    pub(crate) async fn ask(&self, request: &LocalRequest) -> io::Result<()> {
        self.write(&frame(request, MAX_REQUEST_BYTES)?).await
    }

    /// Only for a reply without conversation content. Everything else goes
    /// through the delivery guard of the host.
    pub(crate) async fn refuse(&self, code: Refusal) -> io::Result<()> {
        let refusal = frame(&LocalReply::Refused { code }, MAX_REPLY_BYTES)?;
        self.write(&refusal).await
    }

    pub(crate) async fn opened(&self) -> io::Result<()> {
        let version = WIRE_VERSION;
        self.write(&frame(&LocalReply::Opened { version }, MAX_REPLY_BYTES)?)
            .await
    }

    /// Any reply, without a delivery guard. Only for a stand-in host.
    #[cfg(test)]
    pub(crate) async fn answer(&self, reply: &LocalReply) -> io::Result<()> {
        self.write(&reply_frame(reply)?).await
    }

    pub(crate) async fn uncertain(&self) -> io::Result<()> {
        self.write(&frame(&LocalReply::Uncertain {}, MAX_REPLY_BYTES)?)
            .await
    }

    /// Resolves when the other end closes or sends something out of turn.
    pub(crate) async fn closed(&self) {
        let mut byte = [0; 1];
        loop {
            if self.0.readable().await.is_err() {
                return;
            }
            match self.0.try_read(&mut byte) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => return,
            }
        }
    }

    async fn receive<T: DeserializeOwned>(&self, limit: usize) -> io::Result<Option<T>> {
        let mut length = [0; 4];
        if !self.fill(&mut length).await? {
            return Ok(None);
        }
        let length = usize::try_from(u32::from_be_bytes(length))
            .ok()
            .filter(|length| (1..=limit).contains(length))
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut body = Zeroizing::new(vec![0; length]);
        if !self.fill(&mut body).await? {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // The text of a parse error could quote the message.
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| io::ErrorKind::InvalidData.into())
    }

    /// `false` when the connection ended before the first byte.
    async fn fill(&self, buffer: &mut [u8]) -> io::Result<bool> {
        let mut filled = 0;
        while filled < buffer.len() {
            self.0.readable().await?;
            match self.0.try_read(&mut buffer[filled..]) {
                Ok(0) if filled == 0 => return Ok(false),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => filled += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    async fn write(&self, frame: &[u8]) -> io::Result<()> {
        let mut sent = 0;
        while sent < frame.len() {
            self.0.writable().await?;
            match self.0.try_write(&frame[sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => sent += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

/// One reply as the bytes for the socket.
pub(crate) fn reply_frame(reply: &LocalReply) -> io::Result<Zeroizing<Vec<u8>>> {
    frame(reply, MAX_REPLY_BYTES)
}

fn frame(value: &impl Serialize, limit: usize) -> io::Result<Zeroizing<Vec<u8>>> {
    let body = Zeroizing::new(serde_json::to_vec(value).map_err(|_| io::ErrorKind::InvalidData)?);
    if body.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = u32::try_from(body.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut frame = Zeroizing::new(Vec::with_capacity(body.len() + 4));
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        fs::{self, OpenOptions, Permissions},
        io::Write as _,
        os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    };

    use harw_node_listener::DeviceRecord;
    use harw_node_transport::node_key_fingerprint;
    use harw_protocol::uia::AssistantScope;
    use harw_types::PermissionTier;

    use super::*;
    use crate::session_listener::PEERS_FILE;

    pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    pub(crate) const PROFILE: &str = "default";

    /// A private gateway directory with one enrolled Owner device.
    pub(crate) struct Fixture {
        root: tempfile::TempDir,
        pub(crate) registry: Arc<Registry>,
        pub(crate) devices: DeviceRegistry,
        pub(crate) owner: VerifiedUserMembership,
        pub(crate) instance: AssistantInstanceKey,
        pub(crate) coordinator: (NodeId, [u8; 32]),
    }

    fn private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(bytes)
    }

    impl Fixture {
        pub(crate) fn new() -> TestResult<Self> {
            let root = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir()?;
            let key = [7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
            let fingerprint = node_key_fingerprint(&key).ok_or("fingerprint")?;
            let pins = format!("endpoint|{}\n", data_encoding::HEXLOWER.encode(&key));
            private_file(&root.path().join(PEERS_FILE), pins.as_bytes())?;
            private_file(&root.path().join("user-device-membership-v1.lock"), b"")?;
            let bindings = json!({"version": 1, "revision": 1, "bindings": [{
                "user": "u_10000000000000000000000000000000",
                "device": {
                    "node": "endpoint", "device": "phone",
                    "tenant": "tenant", "fingerprint": fingerprint,
                },
                "issued_revision": 1, "revoked_revision": null,
            }]});
            private_file(
                &root.path().join("user-device-membership-v1.json"),
                &serde_json::to_vec(&bindings)?,
            )?;
            let devices = DeviceRegistry::new(root.path());
            devices.enroll(&enrolled("phone", "endpoint")?)?;
            let registry = Arc::new(Registry::open(root.path().to_path_buf())?);
            let owner =
                registry.owner_provisioning_membership(&DeviceId::try_from_str("phone")?)?;
            let coordinator = (NodeId::try_from_str("gateway")?, [2; 32]);
            Ok(Self {
                root,
                registry,
                devices,
                instance: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: coordinator.0.clone(),
                        issuer_key_fingerprint: coordinator.1,
                        tenant: owner.tenant.clone(),
                        user_id: owner.user_id.clone(),
                    },
                    instance_id: AssistantInstanceId::parse("uia-example")?,
                },
                owner,
                coordinator,
            })
        }

        pub(crate) fn dir(&self) -> &Path {
            self.root.path()
        }

        pub(crate) fn access(&self) -> LocalAccess {
            LocalAccess::new(
                self.dir(),
                PROFILE,
                Arc::clone(&self.registry),
                self.coordinator.clone(),
            )
        }

        fn request(&self) -> Request<'_> {
            Request {
                remote_dir: self.dir(),
                profile: PROFILE,
                instance: &self.instance,
                coordinator: self.coordinator.clone(),
                owner: &self.owner,
                registry: &self.registry,
            }
        }

        fn token(&self) -> TestResult<String> {
            match self.request().apply(None) {
                Ok(Change::Preview { token, .. }) => Ok(token),
                _ => Err("expected a preview".into()),
            }
        }

        pub(crate) fn allow(&self) -> TestResult<Verified> {
            let token = self.token()?;
            let applied = self.request().apply(Some(&token));
            assert!(matches!(applied, Ok(Change::Applied(_))));
            Ok(self.access().verified()?.ok_or("allowed")?)
        }

        pub(crate) fn withdraw(&self) -> TestResult {
            withdraw(self.dir()).map_err(|_| "withdraw".into())
        }

        fn stored(&self) -> TestResult<Policy> {
            Ok(serde_json::from_slice(&fs::read(self.file())?)?)
        }

        fn file(&self) -> PathBuf {
            self.dir().join(FILE)
        }

        /// Replace the stored permission without any review.
        fn rewrite(&self, edit: impl FnOnce(&mut Policy)) -> TestResult {
            let mut policy = self.stored()?;
            edit(&mut policy);
            write_private(&open_private(self.dir())?, FILE, &policy)?;
            Ok(())
        }
    }

    fn enrolled(device: &str, node: &str) -> TestResult<DeviceRecord> {
        Ok(DeviceRecord {
            node_id: NodeId::try_from_str(node)?,
            device: DeviceId::try_from_str(device)?,
            tenant: TenantId::try_from_str("tenant")?,
            tier: PermissionTier::Owner,
            revoked: false,
            label: "fixture".into(),
            approve_optin: false,
        })
    }

    #[test]
    fn off_is_the_default_and_a_preview_writes_nothing() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(fixture.access().verified()?.is_none());
        assert!(LocalAccess::stored(fixture.dir(), PROFILE)?.is_none());
        fixture.token()?;
        assert!(!fixture.file().exists() && !fixture.dir().join(LOCK).exists());
        // Withdrawing nothing creates nothing either.
        fixture.withdraw()?;
        assert!(!fixture.file().exists() && !fixture.dir().join(LOCK).exists());
        Ok(())
    }

    #[test]
    fn only_the_exact_confirmation_allows_and_then_there_is_no_end() -> TestResult {
        let fixture = Fixture::new()?;
        let zeros = "0".repeat(64);
        for wrong in ["", "0000", zeros.as_str()] {
            assert!(matches!(
                fixture.request().apply(Some(wrong)),
                Err(Failure::Token)
            ));
        }
        assert!(fixture.access().verified()?.is_none());
        let verified = fixture.allow()?;
        assert_eq!(verified.proof.uid, effective_uid());
        assert!(verified.proof.instance == fixture.instance && verified.owner == fixture.owner);
        assert!(!fs::read_to_string(fixture.file())?.contains("expir"));
        // Allowing the same again changes nothing, not even the revision.
        assert!(matches!(
            fixture.request().apply(None),
            Ok(Change::Unchanged(_))
        ));
        assert_eq!(fixture.stored()?.revision, verified.revision);
        Ok(())
    }

    #[test]
    fn a_confirmation_is_worthless_after_the_state_changed() -> TestResult {
        let fixture = Fixture::new()?;
        let old = fixture.token()?;
        fixture.allow()?;
        fixture.withdraw()?;
        assert!(matches!(
            fixture.request().apply(Some(&old)),
            Err(Failure::Token)
        ));
        Ok(())
    }

    #[test]
    fn every_changed_fact_ends_the_permission() -> TestResult {
        let fixture = Fixture::new()?;
        let verified = fixture.allow()?;
        let revoked = |access: &LocalAccess| matches!(access.verified(), Err(HostError::Revoked));

        let mut other = fixture.access();
        other.profile = "work".into();
        assert!(revoked(&other));
        let mut other = fixture.access();
        other.coordinator.1 = [3; 32];
        assert!(revoked(&other));

        fixture.rewrite(|policy| policy.uid = policy.uid.wrapping_add(1))?;
        assert!(revoked(&fixture.access()));
        fixture.rewrite(|policy| policy.uid = effective_uid())?;
        assert!(fixture.access().verified()? == Some(verified));

        fixture.rewrite(|policy| policy.owner.issued_revision += 1)?;
        assert!(revoked(&fixture.access()));
        fixture.rewrite(|policy| policy.owner.issued_revision -= 1)?;

        let device = &fixture.owner.device;
        fixture
            .devices
            .set_tier(device, PermissionTier::Maintainer)?;
        assert!(revoked(&fixture.access()));
        fixture.devices.set_tier(device, PermissionTier::Owner)?;
        assert!(fixture.access().verified()?.is_some());
        fixture.devices.mark_revoked(device)?;
        assert!(revoked(&fixture.access()));
        Ok(())
    }

    #[test]
    fn an_unsafe_or_damaged_file_is_an_error_and_never_off() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.allow()?;
        let unreadable = || matches!(fixture.access().verified(), Err(HostError::Storage(_)));

        fs::set_permissions(fixture.file(), Permissions::from_mode(0o644))?;
        assert!(unreadable());
        fs::set_permissions(fixture.file(), Permissions::from_mode(0o600))?;
        assert!(!unreadable());

        let link = fixture.dir().join("second");
        fs::hard_link(fixture.file(), &link)?;
        assert!(unreadable());
        fs::remove_file(&link)?;
        assert!(!unreadable());

        let good = fs::read_to_string(fixture.file())?;
        for damaged in [
            String::new(),
            "{}".into(),
            good.replacen("\"version\":1", "\"version\":2", 1),
            good.replacen('{', "{\"extra\":1,", 1),
            " ".repeat(usize::try_from(MAX_BYTES)? + 1),
        ] {
            fs::write(fixture.file(), damaged)?;
            assert!(unreadable());
            assert!(matches!(withdraw(fixture.dir()), Err(Failure::Unreadable)));
        }
        fs::remove_file(fixture.file())?;
        std::os::unix::fs::symlink("elsewhere", fixture.file())?;
        assert!(unreadable());
        Ok(())
    }

    #[test]
    fn withdrawing_needs_only_the_file_and_can_be_repeated() -> TestResult {
        let fixture = Fixture::new()?;
        let before = fixture.allow()?;
        fixture.devices.mark_revoked(&fixture.owner.device)?;
        fixture.withdraw()?;
        assert!(fixture.access().verified()?.is_none());
        let revision = fixture.stored()?.revision;
        assert!(revision > before.revision);
        fixture.withdraw()?;
        assert_eq!(fixture.stored()?.revision, revision);
        Ok(())
    }

    #[test]
    fn the_local_name_stays_the_same_after_off_and_on() -> TestResult {
        let fixture = Fixture::new()?;
        let first = fixture.allow()?;
        fixture.withdraw()?;
        let second = fixture.allow()?;
        assert!(first.proof == second.proof && second.revision > first.revision);
        let member = &first.proof.member;
        assert!(
            member
                .device
                .as_str()
                .starts_with(LOCAL_OWNER_DEVICE_PREFIX)
        );
        assert_eq!(member.node, fixture.coordinator.0);
        assert_ne!(member.key_fingerprint, fixture.owner.key_fingerprint);
        Ok(())
    }

    #[test]
    fn an_effect_runs_only_under_exactly_the_current_permission() -> TestResult {
        let fixture = Fixture::new()?;
        let first = fixture.allow()?;
        let access = fixture.access();
        let run = |verified: &Verified| {
            let mut effects = 0;
            let result = access.while_current(
                &fixture.instance,
                verified.revision,
                &verified.proof.member,
                &mut || {
                    effects += 1;
                    Ok(())
                },
            );
            (result, effects)
        };
        assert_eq!(run(&first), (Ok(()), 1));
        let mut phone = first.clone();
        phone.proof.member = fixture.owner.clone();
        assert_eq!(run(&phone), (Err(HostError::Revoked), 0));
        fixture.withdraw()?;
        assert_eq!(run(&first), (Err(HostError::Revoked), 0));
        let second = fixture.allow()?;
        assert_eq!(run(&first), (Err(HostError::Revoked), 0));
        assert_eq!(run(&second), (Ok(()), 1));
        // A change in progress is only busy.
        let change = lock_change(&open_private(fixture.dir())?)?;
        assert!(matches!(run(&second), (Err(HostError::Busy(_)), 0)));
        drop(change);
        assert_eq!(run(&second), (Ok(()), 1));
        Ok(())
    }

    #[test]
    fn a_reserved_device_name_blocks_the_permission() -> TestResult {
        let fixture = Fixture::new()?;
        fixture
            .devices
            .enroll(&enrolled("local-owner-fake", "other")?)?;
        assert!(matches!(
            fixture.request().apply(None),
            Err(Failure::Reserved)
        ));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn the_leases_exclude_a_second_holder() -> TestResult {
        let fixture = Fixture::new()?;
        let lease = claim_gateway(fixture.dir()).await;
        assert!(lease.is_some());
        assert!(try_claim_host(fixture.dir())?.is_none());
        // A second gateway gives up and still starts.
        assert!(claim_gateway(fixture.dir()).await.is_none());
        drop(lease);
        assert!(try_claim_host(fixture.dir())?.is_some());
        let client = try_claim_client(fixture.dir())?;
        assert!(client.is_some() && try_claim_client(fixture.dir())?.is_none());
        Ok(())
    }

    #[test]
    fn origins_are_bounded_and_contain_only_ids() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(known_origins(fixture.dir()).is_empty());
        for number in 0..=MAX_ORIGINS {
            remember_origin(fixture.dir(), &ItemId::try_from_str(format!("m-{number}"))?)?;
        }
        let known = known_origins(fixture.dir());
        assert_eq!(known.len(), MAX_ORIGINS);
        assert!(!known.contains("m-0") && known.contains("m-256"));
        Ok(())
    }

    #[tokio::test]
    async fn frames_are_bounded_and_strict() -> TestResult {
        let (host, client) = UnixStream::pair()?;
        let (host, client) = (Wire::new(host), Wire::new(client));
        client.ask(&LocalRequest::Status {}).await?;
        assert!(matches!(
            host.request().await?,
            Some(LocalRequest::Status {})
        ));
        for body in [
            &br#"{"status":{"uid":0}}"#[..],
            br#"{"approve":{}}"#,
            br#"{"submit":{"proof":1,"request_id":"r","text":"t","device":"phone"}}"#,
        ] {
            let mut bytes = u32::try_from(body.len())?.to_be_bytes().to_vec();
            bytes.extend_from_slice(body);
            client.write(&bytes).await?;
            assert!(host.request().await.is_err());
        }
        let long = "\u{1}".repeat(MAX_REQUEST_BYTES);
        let submit = LocalRequest::Submit {
            proof: 1,
            request_id: "r".into(),
            text: long,
        };
        assert!(client.ask(&submit).await.is_err());
        client.write(&u32::MAX.to_be_bytes()).await?;
        assert!(host.request().await.is_err());
        drop(client);
        assert!(host.request().await?.is_none());
        Ok(())
    }
}
