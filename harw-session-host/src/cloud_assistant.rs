//! Separate authenticated Cloud Assistant store and model boundary. No session
//! port, tool registry, filesystem contexts, jobs, or local mobile data.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_nofollow, open_nofollow,
    write_atomic_with_outcome,
};
use harw_protocol::{
    ClientCaps,
    session_wire::{
        CloudAssistantModelSubmitV1, CloudAssistantRecallSubmit, CloudAssistantSnapshot,
        CloudAssistantStatus, CloudAssistantSubmit, CloudAssistantTurn,
        valid_cloud_assistant_model_route,
    },
};
use harw_types::{AuthStrength, PrincipalKind, TrustZone};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{sync::watch, time::Instant};
use zeroize::Zeroizing;

use crate::{ClientIdentity, ConnectionId, HostError, driver::DriverFuture};

mod shared;

const DOMAIN: &[u8] = b"harw.cloud.assistant.v1";
const MAGIC: &[u8; 8] = b"HCAS\x01\0\0\0";
const MAX_FILE: usize = 384 * 1024;
const MAX_ROOM_BYTES: usize = 48 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
const MAX_ANSWER_BYTES: usize = 16 * 1024;
const MAX_TURNS: usize = 64;
const MAX_ATTEMPTS: usize = 128;
const MAX_CONCURRENT_TURNS: usize = 4;
const MAX_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_RECALLED_BYTES: usize = 8 * 1024;
const MAX_RECALLED_TURNS: usize = 4;
const MAX_SUMMARY_BYTES: usize = 4 * 1024;
/// Above either limit the oldest turns are folded into the summary.
const MAX_UNCOVERED_BYTES: usize = 16 * 1024;
const MAX_UNCOVERED_TURNS: usize = 48;
/// What a fold leaves outside of the summary.
const KEPT_BYTES: usize = 8 * 1024;
const KEPT_TURNS: usize = 16;
/// The newest attempt IDs are always kept, so their retry is never paid again.
const KEPT_ATTEMPTS: usize = 64;
/// One message, including a fold before its answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(75);
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(25);
/// Reserved: no message or recall may use this ID.
const SUMMARY_ID: &str = "summary";
const SUMMARY_HEADING: &str = "Summary of the earlier conversation";
const SUMMARY_REQUEST: &str = "Summarize the conversation so far, including any earlier summary \
    in it. Keep facts, decisions, names, numbers, open questions and preferences. Do not invent \
    anything. Write in the language of the conversation, at most about 400 words. Reply with the \
    summary only.";

type Result<T> = std::result::Result<T, HostError>;
type Scope = [u8; 32];

/// Receives a bounded chronological context selected in the same room, plus
/// this message. Production does not give it tools, sessions or other stores.
pub trait CloudAssistantModel: Send + Sync {
    fn answer<'a>(
        &'a self,
        turns: &'a [CloudAssistantTurn],
        text: &'a str,
    ) -> DriverFuture<'a, String>;

    fn model_choices(&self) -> Vec<String> {
        Vec::new()
    }

    fn answer_selected<'a>(
        &'a self,
        turns: &'a [CloudAssistantTurn],
        text: &'a str,
        model: Option<&'a str>,
    ) -> DriverFuture<'a, String> {
        if model.is_some() {
            return Box::pin(async {
                Err(HostError::Denied(
                    "Explicit Assistant model unavailable".into(),
                ))
            });
        }
        self.answer(turns, text)
    }
}

pub struct CloudAssistant {
    root: PathBuf,
    directory: File,
    _owner: File,
    profile: String,
    cipher: XChaCha20Poly1305,
    transaction: Mutex<()>,
    authority: Arc<()>,
    active: Mutex<HashMap<Scope, ActiveTurn>>,
    limit: tokio::sync::Semaphore,
    model: Arc<dyn CloudAssistantModel>,
}

/// Ephemeral proof of one admitted transport and one mounted, fingerprint-bound
/// device room. It is not a user/account identifier and cannot be passed via RPC.
#[derive(Clone)]
pub(crate) struct CloudAssistantGrant {
    scope: Scope,
    connection: ConnectionId,
    authority: Arc<()>,
    reauthorize: Arc<dyn Fn() -> Result<()> + Send + Sync>,
    shared: Option<shared::SharedAccess>,
}

impl CloudAssistantGrant {
    fn require_live(&self, store: &CloudAssistant) -> Result<()> {
        if !Arc::ptr_eq(&self.authority, &store.authority) {
            return Err(scope_denied());
        }
        (self.reauthorize)()
    }

    /// The registry can perform bounded filesystem I/O; call on a blocking worker only.
    fn require_authorized(&self, store: &CloudAssistant) -> Result<()> {
        self.require_live(store)?;
        if let Some(shared) = &self.shared {
            (shared.revalidate_member)()?;
        }
        self.require_live(store)
    }
}

struct ActiveTurn {
    connection: ConnectionId,
    message_id: String,
    revoke: watch::Sender<bool>,
    /// The user's stop, separate from revocation.
    stop: watch::Sender<bool>,
    /// Set right before saving. From then on a stop is refused.
    committing: bool,
    shared_device: Option<shared::DeviceProof>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Room {
    revoked: bool,
    attempts: Vec<String>,
    turns: Vec<CloudAssistantTurn>,
    // Only references, never another copy of recalled text. Legacy records omit this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recalls: Vec<RecallAttempt>,
    // Bind the exact route to the same durable attempt ID. Old rooms omit it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    model_receipts: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared: Option<shared::SharedRoom>,
    // A server without this field cannot open a room that has a summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<Summary>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    /// Newest turn the text covers.
    through: String,
    text: String,
    /// Covered turns were removed, so the snapshot has to show the text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    removed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallAttempt {
    message_id: String,
    selected: Vec<String>,
}

enum Prepared {
    Done(CloudAssistantSnapshot),
    Run {
        /// All stored turns, to build the context again after a fold.
        turns: Vec<CloudAssistantTurn>,
        selected: Vec<String>,
        context: Vec<CloudAssistantTurn>,
        fold: Option<Fold>,
        /// The answer can be saved without a new summary.
        fits: bool,
    },
}

/// The oldest uncovered turns, to be replaced by one summary.
struct Fold {
    /// `through` of the summary that this fold continues.
    previous: Option<String>,
    through: String,
    /// The previous summary, if any, then the folded turns.
    turns: Vec<CloudAssistantTurn>,
}

/// A summary that is not stored yet.
struct Folded {
    previous: Option<String>,
    summary: Summary,
}

impl Fold {
    /// `None` if the model's reply is not usable as a summary.
    fn finish(self, reply: &str) -> Option<Folded> {
        Some(Folded {
            previous: self.previous,
            summary: Summary {
                through: self.through,
                text: summary_text(reply)?,
                removed: false,
            },
        })
    }
}

/// Result of [`CloudAssistant::compact`]. The bytes are the summary and the
/// turns it does not cover, so what a later message can draw on. Covered turns
/// stay stored until the room needs their space and are not counted.
// The host's compact hook calls this.
#[allow(dead_code)]
pub(crate) struct CloudAssistantCompaction {
    pub(crate) bytes_before: usize,
    pub(crate) bytes_after: usize,
    pub(crate) changed: bool,
}

fn storage() -> HostError {
    HostError::Storage("Cloud Assistant could not verify or commit its room".into())
}

fn scope_denied() -> HostError {
    HostError::Denied(
        "Cloud Assistant requires an enrolled remote device and active profile".into(),
    )
}

impl CloudAssistant {
    /// The explicit credential is one private 32-byte random key, distinct
    /// from the Cloud Library key. Never generate or infer it on first use.
    pub fn open(
        root: PathBuf,
        key_file: &Path,
        profile: String,
        model: Arc<dyn CloudAssistantModel>,
    ) -> Result<Self> {
        if !root.is_absolute()
            || !key_file.is_absolute()
            || profile.is_empty()
            || profile.len() > 128
        {
            return Err(storage());
        }
        let key_file = open_nofollow(key_file, OpenMode::read_only()).map_err(|_| storage())?;
        check_private(&key_file)?;
        if key_file.metadata().map_err(|_| storage())?.len() != 32 {
            return Err(storage());
        }
        let mut key = Zeroizing::new(Vec::with_capacity(33));
        key_file
            .take(33)
            .read_to_end(&mut key)
            .map_err(|_| storage())?;
        if key.len() != 32 || key.iter().all(|&b| b == 0) {
            return Err(storage());
        }
        let cipher = XChaCha20Poly1305::new_from_slice(&key).map_err(|_| storage())?;
        let directory = File::from(open_dir_nofollow(&root).map_err(|_| storage())?);
        ensure_owned_directory(&directory).map_err(|_| storage())?;
        if directory.metadata().map_err(|_| storage())?.mode() & 0o077 != 0 {
            return Err(storage());
        }
        let owner = open_beneath(
            directory.as_fd(),
            Path::new(".owner.lock"),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| storage())?;
        check_private(&owner)?;
        owner.try_lock().map_err(|_| storage())?;
        Ok(Self {
            root,
            directory,
            _owner: owner,
            profile,
            cipher,
            model,
            transaction: Mutex::new(()),
            authority: Arc::new(()),
            active: Mutex::new(HashMap::new()),
            limit: tokio::sync::Semaphore::new(MAX_CONCURRENT_TURNS),
        })
    }

    pub(crate) fn admits(identity: &ClientIdentity, caps: ClientCaps) -> bool {
        Self::owner_fields(identity, caps).is_some()
    }

    fn owner_fields(identity: &ClientIdentity, caps: ClientCaps) -> Option<[&str; 4]> {
        if identity.zone != TrustZone::Remote
            || identity.strength != AuthStrength::MutualTls
            || identity
                .authenticated_key_fingerprint
                .is_none_or(|key| key == [0; 32])
            || identity.agent.is_some()
            || identity.principal.kind() != PrincipalKind::Human
            || !caps.observe
            || !caps.steer
        {
            return None;
        }
        let device = identity.device.as_ref()?.as_str();
        let principal = identity.principal.id();
        if principal.strip_prefix("device:") != Some(device) {
            return None;
        }
        let scope = [
            identity.tenant.as_ref()?.as_str(),
            principal,
            device,
            identity.authenticated_node.as_ref()?.as_str(),
        ];
        scope
            .iter()
            .all(|s| !s.is_empty() && s.len() <= 256)
            .then_some(scope)
    }

    fn scope(&self, identity: &ClientIdentity, caps: ClientCaps) -> Result<Scope> {
        let fields = Self::owner_fields(identity, caps).ok_or_else(scope_denied)?;
        let mut digest = Sha256::new();
        digest.update(DOMAIN);
        digest.update(
            identity
                .authenticated_key_fingerprint
                .ok_or_else(scope_denied)?,
        );
        for field in std::iter::once(self.profile.as_str()).chain(fields) {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        Ok(digest.finalize().into())
    }

    pub(crate) fn grant(
        &self,
        identity: &ClientIdentity,
        caps: ClientCaps,
        reauthorize: impl Fn() -> Result<()> + Send + Sync + 'static,
    ) -> Result<CloudAssistantGrant> {
        let grant = CloudAssistantGrant {
            scope: self.scope(identity, caps)?,
            connection: identity.connection,
            authority: Arc::clone(&self.authority),
            reauthorize: Arc::new(reauthorize),
            shared: None,
        };
        grant.require_live(self)?;
        Ok(grant)
    }

    pub(crate) async fn status(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
    ) -> Result<CloudAssistantSnapshot> {
        let disk_grant = grant.clone();
        let result = self
            .disk(move |store| {
                disk_grant.require_live(store)?;
                Ok(snapshot(store.load(&disk_grant.scope)?))
            })
            .await?;
        grant.require_live(self)?;
        Ok(result)
    }

    pub(crate) async fn provision(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
    ) -> Result<CloudAssistantSnapshot> {
        let disk_grant = grant.clone();
        let result = self
            .disk(move |store| {
                disk_grant.require_live(store)?;
                if let Some(room) = store.load(&disk_grant.scope)? {
                    return Ok(snapshot(Some(room)));
                }
                let room = Room {
                    revoked: false,
                    attempts: Vec::new(),
                    turns: Vec::new(),
                    recalls: Vec::new(),
                    model_receipts: BTreeMap::new(),
                    shared: None,
                    summary: None,
                };
                store.save(&disk_grant, &room, None)?;
                Ok(snapshot(Some(room)))
            })
            .await?;
        grant.require_live(self)?;
        Ok(result)
    }

    pub(crate) async fn revoke(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
    ) -> Result<CloudAssistantSnapshot> {
        let disk_grant = grant.clone();
        let result = self
            .disk(move |store| {
                disk_grant.require_live(store)?;
                let mut room = store.load(&disk_grant.scope)?.ok_or(HostError::NotFound)?;
                disk_grant.require_live(store)?;
                // Cancel only this sealed room, even if the following tombstone
                // write is uncertain. The caller gets an error, not false success.
                store.cancel_scope(disk_grant.scope);
                if !room.revoked {
                    room.revoked = true;
                    store.save(&disk_grant, &room, None)?;
                }
                Ok(snapshot(Some(room)))
            })
            .await?;
        grant.require_live(self)?;
        Ok(result)
    }

    fn allowed_models(&self) -> Vec<String> {
        let mut models = self.model.model_choices();
        models.retain(|model| valid_cloud_assistant_model_route(model));
        models.sort_unstable();
        models.dedup();
        models.truncate(128);
        models
    }

    pub(crate) fn has_model_choices(&self) -> bool {
        !self.allowed_models().is_empty()
    }

    pub(crate) async fn models(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
    ) -> Result<Vec<String>> {
        grant.require_live(self)?;
        self.disk(move |store| {
            grant.require_authorized(store)?;
            store.ready_room(&grant)?;
            Ok(store.allowed_models())
        })
        .await
    }

    pub(crate) async fn submit_model(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
        params: CloudAssistantModelSubmitV1,
    ) -> Result<CloudAssistantSnapshot> {
        grant.require_live(self)?;
        let CloudAssistantModelSubmitV1 {
            client_message_id,
            text,
            model,
            mut recall_message_ids,
        } = params;
        if grant.shared.is_some() || !self.allowed_models().contains(&model) {
            return Err(HostError::Denied(
                "Selected Assistant model unavailable".into(),
            ));
        }
        recall_message_ids.sort_unstable();
        if !recall_message_ids.is_empty() && !valid_recall_ids(&recall_message_ids) {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant recall selection".into(),
            ));
        }
        self.submit_pinned(
            grant,
            CloudAssistantSubmit {
                client_message_id,
                text,
            },
            recall_message_ids,
            Some(model),
        )
        .await
    }

    pub(crate) async fn submit(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
        params: CloudAssistantSubmit,
    ) -> Result<CloudAssistantSnapshot> {
        self.submit_pinned(grant, params, Vec::new(), None).await
    }

    pub(crate) async fn submit_with_recall(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
        params: CloudAssistantRecallSubmit,
    ) -> Result<CloudAssistantSnapshot> {
        let CloudAssistantRecallSubmit {
            client_message_id,
            text,
            mut recall_message_ids,
        } = params;
        if !(1..=MAX_RECALLED_TURNS).contains(&recall_message_ids.len()) {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant recall selection".into(),
            ));
        }
        recall_message_ids.sort_unstable();
        if !valid_recall_ids(&recall_message_ids) {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant recall selection".into(),
            ));
        }
        self.submit_pinned(
            grant,
            CloudAssistantSubmit {
                client_message_id,
                text,
            },
            recall_message_ids,
            None,
        )
        .await
    }

    async fn submit_pinned(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
        params: CloudAssistantSubmit,
        selected: Vec<String>,
        model: Option<String>,
    ) -> Result<CloudAssistantSnapshot> {
        grant.require_live(self)?;
        if !valid_id(&params.client_message_id)
            || params.client_message_id == SUMMARY_ID
            || !valid_text(&params.text, MAX_MESSAGE_BYTES)
        {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant message".into(),
            ));
        }
        if selected.iter().any(|id| id == SUMMARY_ID) {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant recall selection".into(),
            ));
        }
        let _slot = self.limit.try_acquire().map_err(|_| busy())?;
        let mut active = self.claim(&grant, &params.client_message_id)?;
        let CloudAssistantSubmit {
            client_message_id: id,
            text,
        } = params;
        let prepared = self
            .disk({
                let (id, text) = (id.clone(), text.clone());
                let disk_grant = grant.clone();
                let revoked = active.revoked.clone();
                let model = model.clone();
                move |store| store.prepare(&disk_grant, &revoked, id, &text, selected, model)
            })
            .await?;
        grant.require_live(self)?;
        active.require_live()?;
        active.require_not_stopped()?;
        let (turns, selected, mut context, fold, fits) = match prepared {
            Prepared::Done(snapshot) => {
                active.begin_commit()?;
                return Ok(snapshot);
            }
            Prepared::Run {
                turns,
                selected,
                context,
                fold,
                fits,
            } => (turns, selected, context, fold, fits),
        };
        let end = Instant::now() + ANSWER_TIMEOUT;
        let mut folded = None;
        if let Some(fold) = fold {
            let until = end.min(Instant::now() + SUMMARY_TIMEOUT);
            let reply = self
                .ask_model(
                    &grant,
                    &mut active,
                    &fold.turns,
                    SUMMARY_REQUEST,
                    model.as_deref(),
                    until,
                )
                .await?;
            // Without a usable summary the next message tries again.
            folded = reply.ok().and_then(|reply| fold.finish(&reply));
            if let Some(Folded { summary, .. }) = &folded {
                let covered = covered_through(&turns, &summary.through);
                context = model_context(Some(summary), &turns, covered, &selected)?;
            }
        }
        if folded.is_none() && !fits {
            // The ID stays used: its fold may have been paid.
            return Err(retention_limit());
        }
        let answer = self
            .ask_model(&grant, &mut active, &context, &text, model.as_deref(), end)
            .await??;
        if !valid_text(&answer, MAX_ANSWER_BYTES) {
            return Err(HostError::Driver(
                "Cloud Assistant model returned no complete answer".into(),
            ));
        }
        grant.require_live(self)?;
        active.require_live()?;
        active.begin_commit()?;
        let disk_grant = grant.clone();
        let revoked = active.revoked.clone();
        let result = self
            .disk(move |store| {
                disk_grant.require_authorized(store)?;
                require_running(Some(&revoked))?;
                let mut room = store.ready_room(&disk_grant)?;
                if room.attempts.last() != Some(&id) {
                    return Err(storage());
                }
                // Summary, new turn and removals are one write.
                if let Some(folded) = folded {
                    apply_fold(&mut room, folded)?;
                }
                room.turns.push(CloudAssistantTurn {
                    client_message_id: id,
                    text,
                    answer,
                });
                trim_covered(&mut room);
                store.save(&disk_grant, &room, Some(&revoked))?;
                Ok(snapshot(Some(room)))
            })
            .await?;
        grant.require_live(self)?;
        active.require_live()?;
        Ok(result)
    }

    /// One model call of a claimed turn. The outer error ends the turn
    /// (stopped, revoked or no longer a member), the inner one is the model's.
    async fn ask_model(
        self: &Arc<Self>,
        grant: &CloudAssistantGrant,
        active: &mut InFlight<'_>,
        turns: &[CloudAssistantTurn],
        text: &str,
        model: Option<&str>,
        until: Instant,
    ) -> Result<Result<String>> {
        if grant.shared.is_some() {
            self.confirm_shared_admission(grant).await?;
        }
        let reply = tokio::select! {
            biased;
            _ = active.revoked.wait_for(|revoked| *revoked) => {
                grant.require_live(self)?;
                return Err(HostError::Revoked);
            },
            _ = active.stopped.wait_for(|stopped| *stopped) => return Err(stopped()),
            error = self.wait_shared_authority_loss(grant), if grant.shared.is_some() => return Err(error),
            result = tokio::time::timeout_at(
                until,
                // Don't construct the adapter future at all if already cancelled.
                async { self.model.answer_selected(turns, text, model).await },
            ) => result.unwrap_or_else(|_| {
                Err(HostError::Driver("Cloud Assistant model timed out".into()))
            }),
        };
        grant.require_live(self)?;
        active.require_live()?;
        active.require_not_stopped()?;
        Ok(reply)
    }

    /// Fold the older turns into the summary now, with the default model. This
    /// adds no message and no attempt ID. The room is busy meanwhile, and
    /// [`Self::cancel_turn`] with the reserved ID `summary` stops it. An error
    /// changes nothing.
    // The host's compact hook calls this.
    #[allow(dead_code)]
    pub(crate) async fn compact(
        self: &Arc<Self>,
        grant: CloudAssistantGrant,
    ) -> Result<CloudAssistantCompaction> {
        grant.require_live(self)?;
        let _slot = self.limit.try_acquire().map_err(|_| busy())?;
        let mut active = self.claim(&grant, SUMMARY_ID)?;
        let disk_grant = grant.clone();
        let (bytes_before, fold) = self
            .disk(move |store| {
                disk_grant.require_authorized(store)?;
                let room = store.ready_room(&disk_grant)?;
                Ok((usable_bytes(&room), plan_fold(&room, true)))
            })
            .await?;
        grant.require_live(self)?;
        active.require_live()?;
        active.require_not_stopped()?;
        let Some(fold) = fold else {
            return Ok(CloudAssistantCompaction {
                bytes_before,
                bytes_after: bytes_before,
                changed: false,
            });
        };
        let until = Instant::now() + SUMMARY_TIMEOUT;
        let reply = self
            .ask_model(
                &grant,
                &mut active,
                &fold.turns,
                SUMMARY_REQUEST,
                None,
                until,
            )
            .await??;
        let folded = fold.finish(&reply).ok_or_else(|| {
            HostError::Driver("Cloud Assistant model returned no usable summary".into())
        })?;
        active.begin_commit()?;
        let disk_grant = grant.clone();
        let revoked = active.revoked.clone();
        let bytes_after = self
            .disk(move |store| {
                disk_grant.require_authorized(store)?;
                require_running(Some(&revoked))?;
                let mut room = store.ready_room(&disk_grant)?;
                apply_fold(&mut room, folded)?;
                trim_covered(&mut room);
                store.save(&disk_grant, &room, Some(&revoked))?;
                Ok(usable_bytes(&room))
            })
            .await?;
        grant.require_live(self)?;
        active.require_live()?;
        Ok(CloudAssistantCompaction {
            bytes_before,
            bytes_after,
            changed: true,
        })
    }

    fn claim(&self, grant: &CloudAssistantGrant, message_id: &str) -> Result<InFlight<'_>> {
        let mut active = self.active.lock().map_err(|_| storage())?;
        grant.require_live(self)?;
        if active.contains_key(&grant.scope) {
            return Err(busy());
        }
        let (revoke, revoked) = watch::channel(false);
        let (stop, stopped) = watch::channel(false);
        active.insert(
            grant.scope,
            ActiveTurn {
                connection: grant.connection,
                message_id: message_id.to_owned(),
                revoke,
                stop,
                committing: false,
                shared_device: grant.shared.as_ref().map(|access| access.proof.clone()),
            },
        );
        Ok(InFlight {
            store: self,
            scope: grant.scope,
            revoked,
            stopped,
        })
    }

    /// Stop exactly this running message of the same connection, or of the same
    /// device in a shared room. `true` means that this run saves no reply.
    /// Never waits and never touches the disk.
    // The host's cancel hook calls this.
    pub(crate) fn cancel_turn(
        &self,
        grant: &CloudAssistantGrant,
        client_message_id: &str,
    ) -> Result<bool> {
        grant.require_live(self)?;
        if !valid_id(client_message_id) {
            return Err(HostError::Protocol(
                "Invalid Cloud Assistant message".into(),
            ));
        }
        let active = self.active.lock().map_err(|_| storage())?;
        let Some(turn) = active.get(&grant.scope) else {
            return Ok(false);
        };
        let same_sender = match &grant.shared {
            Some(access) => turn.shared_device.as_ref() == Some(&access.proof),
            None => turn.shared_device.is_none() && turn.connection == grant.connection,
        };
        if !same_sender || turn.message_id != client_message_id || turn.committing {
            return Ok(false);
        }
        turn.stop.send_replace(true);
        Ok(true)
    }

    fn cancel_scope(&self, scope: Scope) {
        if let Ok(active) = self.active.lock()
            && let Some(turn) = active.get(&scope)
        {
            turn.revoke.send_replace(true);
        }
    }

    fn cancel_shared_device(&self, scope: Scope, device: &shared::DeviceProof) {
        if let Ok(active) = self.active.lock()
            && let Some(turn) = active.get(&scope)
            && turn.shared_device.as_ref() == Some(device)
        {
            turn.revoke.send_replace(true);
        }
    }

    pub(crate) fn cancel_connection(&self, connection: ConnectionId) {
        if let Ok(active) = self.active.lock() {
            for turn in active.values().filter(|turn| turn.connection == connection) {
                turn.revoke.send_replace(true);
            }
        }
    }

    pub(crate) fn cancel_all(&self) {
        if let Ok(active) = self.active.lock() {
            for turn in active.values() {
                turn.revoke.send_replace(true);
            }
        }
    }

    async fn disk<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = store.transaction.lock().map_err(|_| storage())?;
            op(&store)
        })
        .await
        .map_err(|_| storage())?
    }

    fn prepare(
        &self,
        grant: &CloudAssistantGrant,
        revoked: &watch::Receiver<bool>,
        id: String,
        text: &str,
        selected: Vec<String>,
        model: Option<String>,
    ) -> Result<Prepared> {
        grant.require_authorized(self)?;
        require_running(Some(revoked))?;
        let mut room = self.ready_room(grant)?;
        if room.attempts.contains(&id) && room.model_receipts.get(&id) != model.as_ref() {
            return Err(HostError::Protocol(
                "Cloud Assistant message ID reused with different model".into(),
            ));
        }
        let previous_selection = room
            .recalls
            .iter()
            .find(|receipt| receipt.message_id == id)
            .map_or(&[][..], |receipt| receipt.selected.as_slice());
        if room.attempts.contains(&id) && previous_selection != selected.as_slice() {
            return Err(HostError::Protocol(
                "Cloud Assistant message ID reused with different recall".into(),
            ));
        }
        if let Some(turn) = room.turns.iter().find(|turn| turn.client_message_id == id) {
            if turn.text != text {
                return Err(HostError::Protocol(
                    "Cloud Assistant message ID reused".into(),
                ));
            }
            return Ok(Prepared::Done(snapshot(Some(room))));
        }
        // A receipt can outlive the attempt ID of the turn it recalled. That ID
        // was used and answered, even if only the receipt still shows it.
        let recalled = room
            .recalls
            .iter()
            .any(|receipt| receipt.selected.contains(&id));
        if recalled || room.attempts.contains(&id) {
            // A timeout, disconnect or uncertain persistence cannot imply a
            // second billable request. The user may explicitly send again.
            return Err(HostError::Busy(
                "Cloud Assistant delivery was not confirmed; reload before sending again".into(),
            ));
        }
        let fold = plan_fold(&room, false);
        let covered = covered(&room);
        let uncovered = &room.turns[covered..];
        // Covered turns do not count, saving the answer may remove them.
        let fits = uncovered.len() + 1 + usize::from(room.summary.is_some()) <= MAX_TURNS
            && usable_bytes(&room) + text.len() + MAX_ANSWER_BYTES <= MAX_ROOM_BYTES;
        if fold.is_none() && !fits {
            return Err(retention_limit());
        }
        // Resolve authority and capacity before writing an attempt or invoking the provider.
        let context = model_context(room.summary.as_ref(), &room.turns, covered, &selected)?;
        let turns = room.turns.clone();
        if room.attempts.len() >= MAX_ATTEMPTS {
            drop_old_attempts(&mut room);
            if room.attempts.len() >= MAX_ATTEMPTS
                && let Some(summary) = &mut room.summary
                && covered > 0
            {
                room.turns.drain(..covered);
                summary.removed = true;
                drop_old_attempts(&mut room);
            }
            if room.attempts.len() >= MAX_ATTEMPTS {
                return Err(retention_limit());
            }
        }
        if !selected.is_empty() {
            room.recalls.push(RecallAttempt {
                message_id: id.clone(),
                selected: selected.clone(),
            });
        }
        if let Some(model) = model {
            room.model_receipts.insert(id.clone(), model);
        }
        room.attempts.push(id);
        self.save(grant, &room, Some(revoked))?;
        Ok(Prepared::Run {
            turns,
            selected,
            context,
            fold,
            fits,
        })
    }

    fn ready_room(&self, grant: &CloudAssistantGrant) -> Result<Room> {
        let room = self.load(&grant.scope)?.ok_or(HostError::NotFound)?;
        if room.revoked {
            return Err(HostError::Revoked);
        }
        match (&room.shared, &grant.shared) {
            (None, None) => Ok(room),
            (Some(acl), Some(access)) if acl.admits(&access.proof) => Ok(room),
            _ => Err(HostError::Denied(
                "Cloud Assistant room access not granted".into(),
            )),
        }
    }

    fn path(scope: &Scope) -> PathBuf {
        let hex: String = scope.iter().map(|b| format!("{b:02x}")).collect();
        PathBuf::from(format!("{hex}.sealed"))
    }

    fn aad(scope: &Scope) -> Vec<u8> {
        [MAGIC.as_slice(), scope.as_slice()].concat()
    }

    fn load(&self, scope: &Scope) -> Result<Option<Room>> {
        let file = match open_beneath(
            self.directory.as_fd(),
            &Self::path(scope),
            OpenMode::read_only(),
        ) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(storage()),
        };
        check_private(&file)?;
        let length = file.metadata().map_err(|_| storage())?.len();
        if !(48..=MAX_FILE as u64).contains(&length) {
            return Err(storage());
        }
        let mut bytes = Vec::with_capacity(length as usize);
        file.take(MAX_FILE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| storage())?;
        if bytes.len() as u64 != length {
            return Err(storage());
        }
        let (nonce, wire) = bytes
            .strip_prefix(MAGIC)
            .and_then(|bytes| bytes.split_at_checked(24))
            .ok_or_else(storage)?;
        let nonce: [u8; 24] = nonce.try_into().map_err(|_| storage())?;
        let plain = Zeroizing::new(
            self.cipher
                .decrypt(
                    &XNonce::from(nonce),
                    Payload {
                        msg: wire,
                        aad: &Self::aad(scope),
                    },
                )
                .map_err(|_| storage())?,
        );
        let room: Room = serde_json::from_slice(&plain).map_err(|_| storage())?;
        validate_room(&room)?;
        Ok(Some(room))
    }

    fn save(
        &self,
        grant: &CloudAssistantGrant,
        room: &Room,
        revoked: Option<&watch::Receiver<bool>>,
    ) -> Result<()> {
        grant.require_authorized(self)?;
        require_running(revoked)?;
        if room.shared.is_some() != grant.shared.is_some() {
            return Err(scope_denied());
        }
        let scope = &grant.scope;
        validate_room(room)?;
        let plain = Zeroizing::new(serde_json::to_vec(room).map_err(|_| storage())?);
        let mut nonce = [0; 24];
        getrandom::fill(&mut nonce).map_err(|_| storage())?;
        let wire = self
            .cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &plain,
                    aad: &Self::aad(scope),
                },
            )
            .map_err(|_| storage())?;
        let record = [MAGIC.as_slice(), nonce.as_slice(), &wire].concat();
        if record.len() > MAX_FILE {
            return Err(storage());
        }
        let pinned = self.directory.metadata().map_err(|_| storage())?;
        let opened = File::from(open_dir_nofollow(&self.root).map_err(|_| storage())?);
        ensure_owned_directory(&opened).map_err(|_| storage())?;
        let actual = opened.metadata().map_err(|_| storage())?;
        if (pinned.dev(), pinned.ino()) != (actual.dev(), actual.ino())
            || actual.mode() & 0o077 != 0
        {
            return Err(storage());
        }
        grant.require_authorized(self)?;
        require_running(revoked)?;
        match write_atomic_with_outcome(
            &self.root.join(Self::path(scope)),
            &record,
            AtomicWriteOptions::private(),
        )
        .map_err(|_| storage())?
        {
            AtomicWriteOutcome::Committed => self.directory.sync_all().map_err(|_| storage()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(storage()),
        }
    }
}

use std::os::fd::AsFd;

fn busy() -> HostError {
    HostError::Busy("Cloud Assistant is busy".into())
}

fn retention_limit() -> HostError {
    HostError::Storage("Cloud Assistant room reached its retention limit".into())
}

fn stopped() -> HostError {
    HostError::Denied("Cloud Assistant reply stopped".into())
}

struct InFlight<'a> {
    store: &'a CloudAssistant,
    scope: Scope,
    revoked: watch::Receiver<bool>,
    stopped: watch::Receiver<bool>,
}

fn require_running(revoked: Option<&watch::Receiver<bool>>) -> Result<()> {
    if revoked.is_some_and(|signal| *signal.borrow()) {
        Err(HostError::Revoked)
    } else {
        Ok(())
    }
}

impl InFlight<'_> {
    fn require_live(&self) -> Result<()> {
        require_running(Some(&self.revoked))
    }

    fn require_not_stopped(&self) -> Result<()> {
        if *self.stopped.borrow() {
            Err(stopped())
        } else {
            Ok(())
        }
    }

    /// Decide between stopping and saving under the same lock as `cancel_turn`.
    fn begin_commit(&self) -> Result<()> {
        let mut active = self.store.active.lock().map_err(|_| storage())?;
        let turn = active.get_mut(&self.scope).ok_or(HostError::Revoked)?;
        if *turn.stop.borrow() {
            return Err(stopped());
        }
        turn.committing = true;
        Ok(())
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.store.active.lock() {
            active.remove(&self.scope);
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_text(text: &str, max_bytes: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max_bytes
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
}

/// All stored text, including the summary as the snapshot would show it.
fn room_bytes(room: &Room) -> usize {
    summary_bytes(room.summary.as_ref()) + turns_bytes(&room.turns)
}

/// The summary and the turns it does not cover.
fn usable_bytes(room: &Room) -> usize {
    summary_bytes(room.summary.as_ref()) + turns_bytes(&room.turns[covered(room)..])
}

fn turns_bytes(turns: &[CloudAssistantTurn]) -> usize {
    turns.iter().map(turn_bytes).sum()
}

fn summary_bytes(summary: Option<&Summary>) -> usize {
    summary.map_or(0, |summary| SUMMARY_HEADING.len() + summary.text.len())
}

/// The summary in the form of a turn, for the model and for the snapshot.
fn summary_turn(summary: &Summary) -> CloudAssistantTurn {
    CloudAssistantTurn {
        client_message_id: SUMMARY_ID.into(),
        text: SUMMARY_HEADING.into(),
        answer: summary.text.clone(),
    }
}

/// How many of the oldest turns end with `through`. 0 if it is not stored.
fn covered_through(turns: &[CloudAssistantTurn], through: &str) -> usize {
    turns
        .iter()
        .position(|turn| turn.client_message_id == through)
        .map_or(0, |at| at + 1)
}

/// How many of the stored turns the summary covers.
fn covered(room: &Room) -> usize {
    room.summary
        .as_ref()
        .map_or(0, |summary| covered_through(&room.turns, &summary.through))
}

/// The limits of a snapshot, where a needed summary counts as one turn.
fn over_limits(room: &Room) -> bool {
    let shown = room.summary.as_ref().is_some_and(|summary| summary.removed);
    room.turns.len() + usize::from(shown) > MAX_TURNS || room_bytes(room) > MAX_ROOM_BYTES
}

/// Remove the oldest covered turns, but only as many as the limits require.
fn trim_covered(room: &mut Room) {
    while over_limits(room) && covered(room) > 0 {
        room.turns.remove(0);
        if let Some(summary) = &mut room.summary {
            summary.removed = true;
        }
    }
}

/// The turns of a snapshot. A summary comes first once it replaces removed
/// turns. An old room may already have a turn with the reserved ID.
fn shown_turns(
    summary: Option<Summary>,
    mut turns: Vec<CloudAssistantTurn>,
) -> Vec<CloudAssistantTurn> {
    if let Some(summary) = summary.filter(|summary| summary.removed)
        && turns
            .iter()
            .all(|turn| turn.client_message_id != SUMMARY_ID)
    {
        turns.insert(0, summary_turn(&summary));
    }
    turns
}

/// Forget attempt IDs with their receipts, except the newest ones and those
/// whose turn is still stored.
fn drop_old_attempts(room: &mut Room) {
    let recent = room.attempts.len().saturating_sub(KEPT_ATTEMPTS);
    let stored: HashSet<_> = room
        .turns
        .iter()
        .map(|turn| turn.client_message_id.as_str())
        .collect();
    let mut at = 0;
    room.attempts.retain(|id| {
        let keep = at >= recent || stored.contains(id.as_str());
        at += 1;
        keep
    });
    let known: HashSet<_> = room.attempts.iter().map(String::as_str).collect();
    room.recalls
        .retain(|receipt| known.contains(receipt.message_id.as_str()));
    room.model_receipts
        .retain(|id, _| known.contains(id.as_str()));
}

/// Choose what to fold. An automatic fold waits until too much is uncovered, a
/// manual one only needs a folded part that is larger than any summary.
fn plan_fold(room: &Room, manual: bool) -> Option<Fold> {
    let uncovered = &room.turns[covered(room)..];
    if !manual
        && uncovered.len() <= MAX_UNCOVERED_TURNS
        && turns_bytes(uncovered) <= MAX_UNCOVERED_BYTES
    {
        return None;
    }
    let mut kept = 0;
    let mut bytes = 0;
    for turn in uncovered.iter().rev().take(KEPT_TURNS) {
        bytes += turn_bytes(turn);
        if bytes > KEPT_BYTES {
            break;
        }
        kept += 1;
    }
    let folded = &uncovered[..uncovered.len() - kept];
    let through = folded.last()?.client_message_id.clone();
    if manual && turns_bytes(folded) <= MAX_SUMMARY_BYTES + SUMMARY_HEADING.len() {
        return None;
    }
    let previous = room.summary.as_ref();
    Some(Fold {
        previous: previous.map(|summary| summary.through.clone()),
        through,
        turns: previous
            .map(summary_turn)
            .into_iter()
            .chain(folded.iter().cloned())
            .collect(),
    })
}

fn summary_text(reply: &str) -> Option<String> {
    let text = reply.trim();
    let mut end = text.len().min(MAX_SUMMARY_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = &text[..end];
    valid_text(text, MAX_SUMMARY_BYTES).then(|| text.to_owned())
}

/// Put a finished summary into the room it was made from.
fn apply_fold(room: &mut Room, folded: Folded) -> Result<()> {
    let current = room.summary.as_ref();
    if current.map(|summary| &summary.through) != folded.previous.as_ref()
        || covered_through(&room.turns, &folded.summary.through) == 0
    {
        return Err(storage());
    }
    let removed = current.is_some_and(|summary| summary.removed);
    room.summary = Some(Summary {
        removed,
        ..folded.summary
    });
    Ok(())
}

fn valid_recall_ids(sorted: &[String]) -> bool {
    (1..=MAX_RECALLED_TURNS).contains(&sorted.len())
        && sorted.iter().all(|id| valid_id(id))
        && sorted.windows(2).all(|pair| pair[0] < pair[1])
}

fn turn_bytes(turn: &CloudAssistantTurn) -> usize {
    turn.text.len() + turn.answer.len()
}

/// Start with the summary and preselect explicit same-room pairs, then fill
/// the remaining budget with the ordinary contiguous latest tail after the
/// `covered` turns. The model gets one chronological union.
fn model_context(
    summary: Option<&Summary>,
    turns: &[CloudAssistantTurn],
    covered: usize,
    selected: &[String],
) -> Result<Vec<CloudAssistantTurn>> {
    let mut admitted = HashSet::new();
    let mut recalled = 0usize;
    for chosen in selected {
        let Some((ordinal, turn)) = turns
            .iter()
            .enumerate()
            .find(|(_, turn)| turn.client_message_id == *chosen)
        else {
            return Err(HostError::Denied(
                "Cloud Assistant recall selection is not available in this room".into(),
            ));
        };
        recalled += turn_bytes(turn);
        if recalled > MAX_RECALLED_BYTES {
            return Err(HostError::Protocol(
                "Cloud Assistant recall selection exceeds its context budget".into(),
            ));
        }
        admitted.insert(ordinal);
    }
    let mut bytes = summary_bytes(summary) + recalled;
    for (ordinal, turn) in turns.iter().enumerate().skip(covered).rev() {
        if admitted.contains(&ordinal) {
            continue;
        }
        let n = turn_bytes(turn);
        if n > MAX_CONTEXT_BYTES - bytes {
            break;
        }
        bytes += n;
        admitted.insert(ordinal);
    }
    let chosen = turns
        .iter()
        .enumerate()
        .filter(|(ordinal, _)| admitted.contains(ordinal))
        .map(|(_, turn)| turn.clone());
    Ok(summary
        .map(summary_turn)
        .into_iter()
        .chain(chosen)
        .collect())
}

fn validate_room(room: &Room) -> Result<()> {
    if let Some(acl) = &room.shared {
        acl.validate()?;
    }
    let ids: HashSet<_> = room.attempts.iter().map(String::as_str).collect();
    let mut completed = HashSet::new();
    if over_limits(room)
        || room.attempts.len() > MAX_ATTEMPTS
        || ids.len() != room.attempts.len()
        || !room.attempts.iter().all(|id| valid_id(id))
        || !room.turns.iter().all(|turn| {
            let id = turn.client_message_id.as_str();
            ids.contains(id)
                && completed.insert(id)
                && valid_text(&turn.text, MAX_MESSAGE_BYTES)
                && valid_text(&turn.answer, MAX_ANSWER_BYTES)
        })
    {
        return Err(storage());
    }
    if room.summary.as_ref().is_some_and(|summary| {
        !valid_id(&summary.through)
            || !valid_text(&summary.text, MAX_SUMMARY_BYTES)
            || (!summary.removed && !completed.contains(summary.through.as_str()))
    }) {
        return Err(storage());
    }
    if room.model_receipts.len() > room.attempts.len()
        || room.model_receipts.iter().any(|(id, model)| {
            !ids.contains(id.as_str()) || !valid_cloud_assistant_model_route(model)
        })
    {
        return Err(storage());
    }
    let mut recall_receipts = HashSet::new();
    if room.recalls.len() > room.attempts.len()
        || !room.recalls.iter().all(|receipt| {
            if !recall_receipts.insert(receipt.message_id.as_str())
                || !valid_recall_ids(&receipt.selected)
            {
                return false;
            }
            let Some(at) = room
                .attempts
                .iter()
                .position(|id| *id == receipt.message_id)
            else {
                return false;
            };
            receipt.selected.iter().all(|chosen| {
                if completed.contains(chosen.as_str()) {
                    room.attempts[..at].contains(chosen)
                } else {
                    // Only a summary allows the removal of a recalled turn.
                    room.summary.is_some()
                }
            })
        })
    {
        return Err(storage());
    }
    Ok(())
}

fn snapshot(room: Option<Room>) -> CloudAssistantSnapshot {
    let (status, turns) = match room {
        Some(room) if !room.revoked => (
            CloudAssistantStatus::Ready,
            shown_turns(room.summary, room.turns),
        ),
        Some(_) => (CloudAssistantStatus::Revoked, Vec::new()),
        None => (CloudAssistantStatus::Unprovisioned, Vec::new()),
    };
    CloudAssistantSnapshot { status, turns }
}

fn check_private(file: &File) -> Result<()> {
    ensure_private_regular(file).map_err(|_| storage())?;
    if file.metadata().map_err(|_| storage())?.nlink() != 1 {
        return Err(storage());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    pub(super) type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    /// Starts every answer and holds it until released.
    #[derive(Default)]
    pub(super) struct Held {
        pub(super) started: tokio::sync::Notify,
        pub(super) release: tokio::sync::Notify,
        calls: AtomicUsize,
        ended: AtomicUsize,
    }

    /// Counts finished and dropped model futures.
    struct Ended<'a>(&'a AtomicUsize);
    impl Drop for Ended<'_> {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl CloudAssistantModel for Held {
        fn answer<'a>(
            &'a self,
            _: &'a [CloudAssistantTurn],
            _: &'a str,
        ) -> DriverFuture<'a, String> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let _ended = Ended(&self.ended);
                self.started.notify_one();
                self.release.notified().await;
                Ok("Held answer".into())
            })
        }
    }

    pub(super) fn held_store(
        dir: &tempfile::TempDir,
    ) -> std::result::Result<(Arc<CloudAssistant>, Arc<Held>), Box<dyn std::error::Error>> {
        let root = dir.path().join("rooms");
        std::fs::create_dir(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let key = dir.path().join("credential");
        std::fs::write(&key, [8; 32])?;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
        let model = Arc::new(Held::default());
        let erased: Arc<dyn CloudAssistantModel> = model.clone();
        let store = CloudAssistant::open(root, &key, "profile".into(), erased)?;
        Ok((Arc::new(store), model))
    }

    pub(super) fn grant_on(store: &CloudAssistant, connection: u64) -> CloudAssistantGrant {
        CloudAssistantGrant {
            scope: [1; 32],
            connection: ConnectionId(connection),
            authority: Arc::clone(&store.authority),
            reauthorize: Arc::new(|| Ok(())),
            shared: None,
        }
    }

    pub(super) fn send(
        store: &Arc<CloudAssistant>,
        grant: &CloudAssistantGrant,
        id: &str,
    ) -> tokio::task::JoinHandle<Result<CloudAssistantSnapshot>> {
        let (store, grant) = (Arc::clone(store), grant.clone());
        let params = CloudAssistantSubmit {
            client_message_id: id.into(),
            text: "Private message".into(),
        };
        tokio::spawn(async move { store.submit(grant, params).await })
    }

    pub(super) fn was_stopped(result: &Result<CloudAssistantSnapshot>) -> bool {
        matches!(result, Err(HostError::Denied(text)) if text == "Cloud Assistant reply stopped")
    }

    #[tokio::test]
    async fn stop_ends_the_exact_message_and_frees_the_room() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = held_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.provision(grant.clone()).await?;
        assert!(!store.cancel_turn(&grant, "message-one")?);

        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        assert!(store.cancel_turn(&grant, "message-one")?);
        assert!(was_stopped(&running.await?));
        assert_eq!(model.ended.load(Ordering::SeqCst), 1);
        assert!(store.status(grant.clone()).await?.turns.is_empty());

        // The stopped ID stays used and never calls the model again.
        assert!(matches!(
            send(&store, &grant, "message-one").await?,
            Err(HostError::Busy(_))
        ));
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);

        let next = send(&store, &grant, "message-two");
        model.started.notified().await;
        model.release.notify_one();
        let turns = next.await??.turns;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].client_message_id, "message-two");
        assert!(!store.cancel_turn(&grant, "message-two")?);
        Ok(())
    }

    #[tokio::test]
    async fn stop_ignores_other_messages_and_connections() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = held_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.provision(grant.clone()).await?;
        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        assert!(!store.cancel_turn(&grant, "message-two")?);
        assert!(!store.cancel_turn(&grant_on(&store, 2), "message-one")?);
        for invalid in ["", "with space"] {
            assert!(matches!(
                store.cancel_turn(&grant, invalid),
                Err(HostError::Protocol(_))
            ));
        }
        model.release.notify_one();
        assert_eq!(running.await??.turns.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn stop_and_saving_exclude_each_other() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, _model) = held_store(&dir)?;
        let grant = grant_on(&store, 1);

        let saving = store.claim(&grant, "message-one")?;
        saving.begin_commit()?;
        assert!(!store.cancel_turn(&grant, "message-one")?);
        assert!(saving.require_not_stopped().is_ok());
        drop(saving);

        let stopping = store.claim(&grant, "message-two")?;
        assert!(store.cancel_turn(&grant, "message-two")?);
        assert!(store.cancel_turn(&grant, "message-two")?);
        assert!(stopping.require_not_stopped().is_err());
        assert!(stopping.begin_commit().is_err());
        assert!(stopping.require_live().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn revocation_and_connection_loss_still_answer_revoked() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = held_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.provision(grant.clone()).await?;
        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        store.cancel_connection(ConnectionId(1));
        assert!(matches!(running.await?, Err(HostError::Revoked)));

        let running = send(&store, &grant, "message-two");
        model.started.notified().await;
        store.revoke(grant.clone()).await?;
        assert!(matches!(running.await?, Err(HostError::Revoked)));
        Ok(())
    }

    /// What the model was asked: the IDs of its turns, the text and the model.
    pub(super) struct Asked {
        pub(super) ids: Vec<String>,
        text: String,
        model: Option<String>,
    }

    #[derive(Clone)]
    pub(super) enum OnFold {
        Reply(String),
        Fail,
        Hold,
    }

    /// Answers at once unless told otherwise, and records every call.
    pub(super) struct Scripted {
        pub(super) asked: Mutex<Vec<Asked>>,
        pub(super) on_fold: Mutex<OnFold>,
        answer: Mutex<String>,
        hold_answer: AtomicBool,
        pub(super) started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        ended: AtomicUsize,
    }

    impl Scripted {
        /// For each call so far, whether it asked for a summary.
        fn folds(&self) -> Vec<bool> {
            let asked = lock(&self.asked);
            asked
                .iter()
                .map(|asked| asked.text == SUMMARY_REQUEST)
                .collect()
        }

        fn ids(&self, call: usize) -> Vec<String> {
            lock(&self.asked)[call].ids.clone()
        }
    }

    impl CloudAssistantModel for Scripted {
        fn model_choices(&self) -> Vec<String> {
            vec!["api/model-a".into()]
        }

        fn answer<'a>(
            &'a self,
            turns: &'a [CloudAssistantTurn],
            text: &'a str,
        ) -> DriverFuture<'a, String> {
            self.answer_selected(turns, text, None)
        }

        fn answer_selected<'a>(
            &'a self,
            turns: &'a [CloudAssistantTurn],
            text: &'a str,
            model: Option<&'a str>,
        ) -> DriverFuture<'a, String> {
            Box::pin(async move {
                let _ended = Ended(&self.ended);
                lock(&self.asked).push(Asked {
                    ids: ids(turns),
                    text: text.to_owned(),
                    model: model.map(str::to_owned),
                });
                let reply = if text == SUMMARY_REQUEST {
                    lock(&self.on_fold).clone()
                } else if self.hold_answer.load(Ordering::SeqCst) {
                    OnFold::Hold
                } else {
                    OnFold::Reply(lock(&self.answer).clone())
                };
                match reply {
                    OnFold::Reply(text) => Ok(text),
                    OnFold::Fail => Err(HostError::Driver("Scripted failure".into())),
                    OnFold::Hold => {
                        self.started.notify_one();
                        self.release.notified().await;
                        Ok("Held reply".into())
                    }
                }
            })
        }
    }

    pub(super) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn ids(turns: &[CloudAssistantTurn]) -> Vec<String> {
        turns
            .iter()
            .map(|turn| turn.client_message_id.clone())
            .collect()
    }

    /// Opens the rooms in `dir` again if they already exist.
    pub(super) fn scripted_store(
        dir: &tempfile::TempDir,
    ) -> std::result::Result<(Arc<CloudAssistant>, Arc<Scripted>), Box<dyn std::error::Error>> {
        let root = dir.path().join("rooms");
        let key = dir.path().join("credential");
        if !root.exists() {
            std::fs::create_dir(&root)?;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
            std::fs::write(&key, [8; 32])?;
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
        }
        let model = Arc::new(Scripted {
            asked: Mutex::default(),
            on_fold: Mutex::new(OnFold::Reply("They planned a garden.".into())),
            answer: Mutex::new("Answer".into()),
            hold_answer: AtomicBool::new(false),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            ended: AtomicUsize::new(0),
        });
        let erased: Arc<dyn CloudAssistantModel> = model.clone();
        let store = CloudAssistant::open(root, &key, "profile".into(), erased)?;
        Ok((Arc::new(store), model))
    }

    /// `count` finished turns `old-0`, `old-1` and so on of `bytes` bytes each.
    pub(super) fn old_turns(count: usize, bytes: usize) -> Vec<CloudAssistantTurn> {
        (0..count)
            .map(|n| CloudAssistantTurn {
                client_message_id: format!("old-{n}"),
                text: "q".repeat(bytes / 2),
                answer: "a".repeat(bytes - bytes / 2),
            })
            .collect()
    }

    fn room_of(turns: Vec<CloudAssistantTurn>, summary: Option<Summary>) -> Room {
        Room {
            revoked: false,
            attempts: ids(&turns),
            turns,
            recalls: Vec::new(),
            model_receipts: BTreeMap::new(),
            shared: None,
            summary,
        }
    }

    fn stored(store: &CloudAssistant, grant: &CloudAssistantGrant) -> Result<Room> {
        store.load(&grant.scope)?.ok_or(HostError::NotFound)
    }

    fn through(room: &Room) -> Option<&str> {
        room.summary
            .as_ref()
            .map(|summary| summary.through.as_str())
    }

    fn names(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|n| format!("old-{n}")).collect()
    }

    async fn ask(
        store: &Arc<CloudAssistant>,
        grant: &CloudAssistantGrant,
        id: &str,
    ) -> Result<CloudAssistantSnapshot> {
        let params = CloudAssistantSubmit {
            client_message_id: id.into(),
            text: "Private message".into(),
        };
        store.submit(grant.clone(), params).await
    }

    async fn ask_with_recall(
        store: &Arc<CloudAssistant>,
        grant: &CloudAssistantGrant,
        id: &str,
        recalled: &str,
    ) -> Result<CloudAssistantSnapshot> {
        let params = CloudAssistantRecallSubmit {
            client_message_id: id.into(),
            text: "Private message".into(),
            recall_message_ids: vec![recalled.into()],
        };
        store.submit_with_recall(grant.clone(), params).await
    }

    #[tokio::test]
    async fn too_much_uncovered_text_or_turns_are_folded_before_the_answer() -> TestResult {
        // 20 KiB in 10 turns, then 49 tiny turns.
        for (count, bytes, folded) in [(10, 2048, 6), (49, 10, 33)] {
            let dir = tempfile::tempdir()?;
            let (store, model) = scripted_store(&dir)?;
            let grant = grant_on(&store, 1);
            store.save(&grant, &room_of(old_turns(count, bytes), None), None)?;
            let shown = store
                .submit_model(
                    grant.clone(),
                    CloudAssistantModelSubmitV1 {
                        client_message_id: "message-one".into(),
                        text: "Private message".into(),
                        model: "api/model-a".into(),
                        recall_message_ids: Vec::new(),
                    },
                )
                .await?;
            // Nothing had to be removed, so the summary is not shown.
            assert_eq!(shown.turns.len(), count + 1);
            assert_eq!(shown.turns[0].client_message_id, "old-0");
            assert_eq!(model.folds(), [true, false]);
            assert_eq!(model.ids(0), names(0..folded));
            let mut context = vec![SUMMARY_ID.to_owned()];
            context.extend(names(folded..count));
            assert_eq!(model.ids(1), context);
            assert!(count - folded <= KEPT_TURNS && (count - folded) * bytes <= KEPT_BYTES);
            assert!(
                lock(&model.asked)
                    .iter()
                    .all(|asked| asked.model.as_deref() == Some("api/model-a"))
            );
            let room = stored(&store, &grant)?;
            assert_eq!(through(&room), Some(format!("old-{}", folded - 1).as_str()));

            // The next message uses the stored summary without another fold.
            ask(&store, &grant, "message-two").await?;
            assert_eq!(model.folds(), [true, false, false]);
            assert_eq!(model.ids(2)[0], SUMMARY_ID);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_room_accepts_messages_without_end() -> TestResult {
        for answer_bytes in [8, 1500] {
            let dir = tempfile::tempdir()?;
            let (store, model) = scripted_store(&dir)?;
            *lock(&model.answer) = "a".repeat(answer_bytes);
            let grant = grant_on(&store, 1);
            store.provision(grant.clone()).await?;
            for n in 0..210 {
                let id = format!("message-{n}");
                let turns = ask(&store, &grant, &id).await?.turns;
                assert!(turns.len() <= MAX_TURNS && turns_bytes(&turns) <= MAX_ROOM_BYTES);
                assert_eq!(ids(&turns).last(), Some(&id));
                let unique: HashSet<_> = ids(&turns).into_iter().collect();
                assert_eq!(unique.len(), turns.len());
                // The summary is shown exactly when it replaces removed turns.
                if turns[0].client_message_id == "message-0" {
                    assert_eq!(turns.len(), n + 1);
                } else {
                    assert_eq!(turns[0].client_message_id, SUMMARY_ID);
                }
            }
            let folds = lock(&model.asked)
                .iter()
                .filter(|asked| asked.text == SUMMARY_REQUEST)
                .map(|asked| asked.ids[0].clone())
                .collect::<Vec<_>>();
            assert_eq!(folds[0], "message-0");
            assert!(folds.len() > 1 && folds[1..].iter().all(|id| id == SUMMARY_ID));
            drop(store);

            let (store, model) = scripted_store(&dir)?;
            let grant = grant_on(&store, 1);
            let turns = store.status(grant.clone()).await?.turns;
            assert_eq!(turns[0].client_message_id, SUMMARY_ID);
            assert_eq!(turns[0].text, SUMMARY_HEADING);
            ask(&store, &grant, "after-reopening").await?;
            assert_eq!(model.folds().last(), Some(&false));
        }
        Ok(())
    }

    #[test]
    fn rooms_without_a_summary_keep_their_format() -> TestResult {
        let old = r#"{"revoked":false,"attempts":["summary"],"turns":[{"client_message_id":"summary","text":"q","answer":"a"}]}"#;
        let mut room: Room = serde_json::from_str(old)?;
        // An old room may already use the ID that is reserved now.
        validate_room(&room)?;
        assert_eq!(serde_json::to_string(&room)?, old);
        room.summary = Some(Summary {
            through: "gone".into(),
            text: "Text".into(),
            removed: true,
        });
        validate_room(&room)?;
        assert_eq!(ids(&snapshot(Some(room)).turns), [SUMMARY_ID]);
        Ok(())
    }

    #[test]
    fn a_summary_needs_its_newest_turn_or_removed_turns() {
        let mut room = room_of(
            old_turns(3, 10),
            Some(Summary {
                through: "gone".into(),
                text: "Text".into(),
                removed: false,
            }),
        );
        assert!(validate_room(&room).is_err());
        room.summary = room.summary.take().map(|summary| Summary {
            through: "old-1".into(),
            ..summary
        });
        assert!(validate_room(&room).is_ok());
        assert_eq!(covered(&room), 2);
        let long = "\u{e4}".repeat(MAX_SUMMARY_BYTES);
        assert_eq!(
            summary_text(&format!(" x{long}")).map(|text| text.len()),
            Some(MAX_SUMMARY_BYTES - 1)
        );
        assert!(summary_text(" \n ").is_none());
    }

    #[tokio::test]
    async fn a_failed_summary_deletes_nothing_and_is_tried_again() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.save(&grant, &room_of(old_turns(10, 2048), None), None)?;
        for (n, on_fold) in [OnFold::Fail, OnFold::Reply("  ".into())]
            .into_iter()
            .enumerate()
        {
            *lock(&model.on_fold) = on_fold;
            let turns = ask(&store, &grant, &format!("message-{n}")).await?.turns;
            assert_eq!(turns.len(), 11 + n);
            assert!(stored(&store, &grant)?.summary.is_none());
        }
        assert_eq!(model.folds(), [true, false, true, false]);
        assert_eq!(model.ids(1).last().map(String::as_str), Some("old-9"));

        // A full room of an older server has no space without a summary.
        store.save(&grant, &room_of(old_turns(64, 10), None), None)?;
        *lock(&model.on_fold) = OnFold::Fail;
        assert!(matches!(
            ask(&store, &grant, "message-full").await,
            Err(HostError::Storage(text)) if text == "Cloud Assistant room reached its retention limit"
        ));
        assert_eq!(model.folds()[4..], [true]);
        let room = stored(&store, &grant)?;
        assert_eq!(ids(&room.turns), names(0..64));
        assert!(room.summary.is_none());
        // Its fold may have been paid, so the same ID never asks again.
        assert!(matches!(
            ask(&store, &grant, "message-full").await,
            Err(HostError::Busy(_))
        ));
        assert_eq!(model.folds().len(), 5);

        *lock(&model.on_fold) = OnFold::Reply("They planned a garden.".into());
        let turns = ask(&store, &grant, "message-next").await?.turns;
        assert_eq!(model.folds()[5..], [true, false]);
        assert_eq!(turns.len(), MAX_TURNS);
        assert_eq!(turns[0].client_message_id, SUMMARY_ID);
        Ok(())
    }

    #[tokio::test]
    async fn receipts_and_retries_survive_the_removal_of_turns() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        *lock(&model.answer) = "a".repeat(2048);
        let grant = grant_on(&store, 1);
        store.save(&grant, &room_of(old_turns(10, 2048), None), None)?;
        ask_with_recall(&store, &grant, "with-recall", "old-1").await?;
        // Summary, recalled turn, then the uncovered turns.
        let mut context = vec![SUMMARY_ID.to_owned(), "old-1".to_owned()];
        context.extend(names(6..10));
        assert_eq!(model.ids(1), context);

        let mut sent = 0;
        while ids(&stored(&store, &grant)?.turns).contains(&"old-1".to_owned()) {
            assert!(sent < 64, "covered turns were never removed");
            ask(&store, &grant, &format!("message-{sent}")).await?;
            sent += 1;
        }
        let room = stored(&store, &grant)?;
        assert_eq!(room.recalls[0].selected, ["old-1"]);
        let calls = model.folds().len();
        assert!(
            ask_with_recall(&store, &grant, "with-recall", "old-1")
                .await
                .is_ok()
        );
        assert!(matches!(
            ask_with_recall(&store, &grant, "with-recall", "old-9").await,
            Err(HostError::Protocol(_))
        ));
        // A known message without its turn cannot be verified.
        assert!(matches!(
            ask(&store, &grant, "old-1").await,
            Err(HostError::Busy(_))
        ));
        assert_eq!(model.folds().len(), calls);
        ask(&store, &grant, "unknown").await?;
        assert!(model.folds().len() > calls);
        Ok(())
    }

    #[tokio::test]
    async fn only_old_unanswered_attempts_are_forgotten() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        let mut room = room_of(old_turns(10, 10), None);
        room.attempts
            .extend((0..118).map(|n| format!("failed-{n}")));
        room.recalls.push(RecallAttempt {
            message_id: "failed-1".into(),
            selected: vec!["old-0".into()],
        });
        for id in ["old-0", "failed-0", "failed-117"] {
            room.model_receipts.insert(id.into(), "api/model-a".into());
        }
        store.save(&grant, &room, None)?;
        ask(&store, &grant, "message-one").await?;
        let mut expected = names(0..10);
        expected.extend((54..118).map(|n| format!("failed-{n}")));
        expected.push("message-one".into());
        let room = stored(&store, &grant)?;
        assert_eq!(room.attempts, expected);
        assert!(room.recalls.is_empty());
        assert_eq!(
            room.model_receipts.keys().collect::<Vec<_>>(),
            ["failed-117", "old-0"]
        );
        assert!(matches!(
            ask(&store, &grant, "failed-54").await,
            Err(HostError::Busy(_))
        ));

        // Covered turns make room for attempts, too.
        let mut room = room_of(
            old_turns(64, 10),
            Some(Summary {
                through: "old-63".into(),
                text: "Text".into(),
                removed: false,
            }),
        );
        room.attempts.extend((0..64).map(|n| format!("failed-{n}")));
        store.save(&grant, &room, None)?;
        let turns = ask(&store, &grant, "message-two").await?.turns;
        assert_eq!(ids(&turns), [SUMMARY_ID, "message-two"]);
        assert_eq!(stored(&store, &grant)?.attempts.len(), KEPT_ATTEMPTS + 1);
        assert_eq!(model.folds(), [false, false]);
        assert_eq!(model.ids(1), [SUMMARY_ID]);
        Ok(())
    }

    #[tokio::test]
    async fn a_forgotten_id_in_a_kept_receipt_is_never_paid_again() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        let mut room = room_of(
            old_turns(3, 10),
            Some(Summary {
                through: "forgotten".into(),
                text: "Text".into(),
                removed: true,
            }),
        );
        room.recalls.push(RecallAttempt {
            message_id: "old-1".into(),
            selected: vec!["forgotten".into()],
        });
        store.save(&grant, &room, None)?;
        assert!(matches!(
            ask(&store, &grant, "forgotten").await,
            Err(HostError::Busy(_))
        ));
        assert!(model.folds().is_empty());
        assert_eq!(stored(&store, &grant)?.attempts, names(0..3));
        // The refusal leaves the room usable.
        ask(&store, &grant, "unknown").await?;
        assert_eq!(model.folds(), [false]);
        Ok(())
    }

    #[tokio::test]
    async fn a_slow_summary_leaves_time_for_the_answer() -> TestResult {
        for hold_answer in [false, true] {
            let dir = tempfile::tempdir()?;
            let (store, model) = scripted_store(&dir)?;
            let grant = grant_on(&store, 1);
            store.save(&grant, &room_of(old_turns(10, 2048), None), None)?;
            *lock(&model.on_fold) = OnFold::Hold;
            model.hold_answer.store(hold_answer, Ordering::SeqCst);
            let running = send(&store, &grant, "message-one");
            model.started.notified().await;
            tokio::time::pause();
            let begin = Instant::now();
            tokio::time::advance(SUMMARY_TIMEOUT + Duration::from_millis(10)).await;
            if hold_answer {
                model.started.notified().await;
                tokio::time::advance(ANSWER_TIMEOUT - SUMMARY_TIMEOUT).await;
                assert!(matches!(running.await?, Err(HostError::Driver(_))));
            } else {
                assert_eq!(running.await??.turns.len(), 11);
            }
            assert!(begin.elapsed() <= ANSWER_TIMEOUT + Duration::from_secs(1));
            assert_eq!(model.folds(), [true, false]);
            assert_eq!(model.ended.load(Ordering::SeqCst), 2);
            assert!(stored(&store, &grant)?.summary.is_none());
            tokio::time::resume();
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_ends_the_running_summary_and_changes_nothing() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.save(&grant, &room_of(old_turns(10, 2048), None), None)?;
        *lock(&model.on_fold) = OnFold::Hold;
        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        assert!(store.cancel_turn(&grant, "message-one")?);
        assert!(was_stopped(&running.await?));
        assert_eq!(model.ended.load(Ordering::SeqCst), 1);
        let room = stored(&store, &grant)?;
        assert_eq!(ids(&room.turns), names(0..10));
        assert!(room.summary.is_none());
        assert!(matches!(
            ask(&store, &grant, "message-one").await,
            Err(HostError::Busy(_))
        ));
        assert_eq!(model.folds(), [true]);
        Ok(())
    }

    #[tokio::test]
    async fn a_revocation_ends_the_running_summary_and_hides_the_stored_one() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        let summary = Summary {
            through: "gone".into(),
            text: "Text".into(),
            removed: true,
        };
        store.save(&grant, &room_of(old_turns(10, 2048), Some(summary)), None)?;
        let before = store.status(grant.clone()).await?;
        assert_eq!(before.turns[0].client_message_id, SUMMARY_ID);
        assert_eq!(before.turns.len(), 11);
        *lock(&model.on_fold) = OnFold::Hold;
        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        // The new summary continues the earlier one.
        assert_eq!(model.ids(0)[0], SUMMARY_ID);
        let revoked = store.revoke(grant.clone()).await?;
        assert!(matches!(running.await?, Err(HostError::Revoked)));
        assert_eq!(revoked.status, CloudAssistantStatus::Revoked);
        assert!(revoked.turns.is_empty());
        assert!(store.status(grant.clone()).await?.turns.is_empty());
        assert!(store.compact(grant.clone()).await.is_err());
        assert_eq!(through(&stored(&store, &grant)?), Some("gone"));
        assert_eq!(model.folds(), [true]);
        Ok(())
    }

    #[tokio::test]
    async fn the_summary_id_is_reserved() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.provision(grant.clone()).await?;
        assert!(matches!(
            ask(&store, &grant, SUMMARY_ID).await,
            Err(HostError::Protocol(text)) if text == "Invalid Cloud Assistant message"
        ));
        assert!(matches!(
            ask_with_recall(&store, &grant, "message-one", SUMMARY_ID).await,
            Err(HostError::Protocol(text)) if text == "Invalid Cloud Assistant recall selection"
        ));
        assert!(model.folds().is_empty());
        assert!(stored(&store, &grant)?.attempts.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_manual_compaction_only_replaces_what_the_model_reads() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.save(&grant, &room_of(old_turns(3, 100), None), None)?;
        let small = store.compact(grant.clone()).await?;
        assert!(!small.changed);
        assert_eq!((small.bytes_before, small.bytes_after), (300, 300));
        assert!(model.folds().is_empty());

        store.save(&grant, &room_of(old_turns(14, 1024), None), None)?;
        *lock(&model.on_fold) = OnFold::Fail;
        assert!(store.compact(grant.clone()).await.is_err());
        assert!(stored(&store, &grant)?.summary.is_none());

        let text = "They planned a garden.";
        *lock(&model.on_fold) = OnFold::Reply(text.into());
        let large = store.compact(grant.clone()).await?;
        assert!(large.changed);
        assert_eq!(large.bytes_before, 14 * 1024);
        assert_eq!(
            large.bytes_after,
            KEPT_BYTES + SUMMARY_HEADING.len() + text.len()
        );
        let room = stored(&store, &grant)?;
        assert_eq!(through(&room), Some("old-5"));
        assert_eq!(ids(&room.turns), names(0..14));
        assert_eq!(room.attempts, names(0..14));
        assert!(!store.compact(grant.clone()).await?.changed);
        assert_eq!(model.folds(), [true, true]);
        assert!(lock(&model.asked).iter().all(|asked| asked.model.is_none()));
        Ok(())
    }

    #[tokio::test]
    async fn a_manual_compaction_and_an_answer_exclude_each_other() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (store, model) = scripted_store(&dir)?;
        let grant = grant_on(&store, 1);
        store.save(&grant, &room_of(old_turns(14, 1024), None), None)?;
        model.hold_answer.store(true, Ordering::SeqCst);
        let running = send(&store, &grant, "message-one");
        model.started.notified().await;
        assert!(matches!(
            store.compact(grant.clone()).await,
            Err(HostError::Busy(_))
        ));
        assert!(!store.cancel_turn(&grant, SUMMARY_ID)?);
        model.release.notify_one();
        assert_eq!(running.await??.turns.len(), 15);

        *lock(&model.on_fold) = OnFold::Hold;
        let compacting = tokio::spawn({
            let (store, grant) = (Arc::clone(&store), grant.clone());
            async move { store.compact(grant).await }
        });
        model.started.notified().await;
        assert!(matches!(
            ask(&store, &grant, "message-two").await,
            Err(HostError::Busy(_))
        ));
        assert!(store.cancel_turn(&grant, SUMMARY_ID)?);
        assert!(matches!(
            compacting.await?,
            Err(HostError::Denied(text)) if text == "Cloud Assistant reply stopped"
        ));
        let room = stored(&store, &grant)?;
        assert!(room.summary.is_none());
        assert_eq!(room.turns.len(), 15);
        // The refused message was never recorded and can be sent now.
        model.hold_answer.store(false, Ordering::SeqCst);
        ask(&store, &grant, "message-two").await?;
        Ok(())
    }

    struct Echo(AtomicUsize);
    impl CloudAssistantModel for Echo {
        fn model_choices(&self) -> Vec<String> {
            vec!["api/model-a".into(), "api/model-b".into()]
        }
        fn answer_selected<'a>(
            &'a self,
            turns: &'a [CloudAssistantTurn],
            text: &'a str,
            model: Option<&'a str>,
        ) -> DriverFuture<'a, String> {
            match model {
                Some(model) => {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move { Ok(model.to_owned()) })
                }
                None => self.answer(turns, text),
            }
        }
        fn answer<'a>(
            &'a self,
            _: &'a [CloudAssistantTurn],
            _: &'a str,
        ) -> DriverFuture<'a, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("Only this scoped room".into()) })
        }
    }

    #[tokio::test]
    async fn explicit_provision_replay_and_revoke_survive_reopen()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("rooms");
        std::fs::create_dir(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let key = dir.path().join("credential");
        std::fs::write(&key, [8; 32])?;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
        let model = Arc::new(Echo(AtomicUsize::new(0)));
        let open = || {
            let erased: Arc<dyn CloudAssistantModel> = model.clone();
            CloudAssistant::open(root.clone(), &key, "profile".into(), erased).map(Arc::new)
        };
        let assistant = open()?;
        let owner = [1; 32];
        let other = [2; 32];
        let grant = |store: &CloudAssistant, scope| CloudAssistantGrant {
            scope,
            connection: ConnectionId(1),
            authority: Arc::clone(&store.authority),
            reauthorize: Arc::new(|| Ok(())),
            shared: None,
        };
        let submit = || CloudAssistantSubmit {
            client_message_id: "message-one".into(),
            text: "Private message".into(),
        };
        assert_eq!(
            assistant.status(grant(&assistant, owner)).await?.status,
            CloudAssistantStatus::Unprovisioned
        );
        assert!(matches!(
            assistant.submit(grant(&assistant, owner), submit()).await,
            Err(HostError::NotFound)
        ));
        assert_eq!(
            assistant.provision(grant(&assistant, owner)).await?.status,
            CloudAssistantStatus::Ready
        );
        for _ in 0..2 {
            assert_eq!(
                assistant
                    .submit(grant(&assistant, owner), submit())
                    .await?
                    .turns
                    .len(),
                1
            );
        }
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        let select = |model: &str| CloudAssistantModelSubmitV1 {
            client_message_id: "message-model".into(),
            text: "Choose a model".into(),
            model: model.into(),
            recall_message_ids: Vec::new(),
        };
        assert_eq!(
            assistant.models(grant(&assistant, owner)).await?,
            vec!["api/model-a", "api/model-b"]
        );
        assert!(
            assistant
                .submit_model(grant(&assistant, owner), select("api/not-allowed"))
                .await
                .is_err()
        );
        assert_eq!(
            assistant
                .submit_model(grant(&assistant, owner), select("api/model-a"))
                .await?
                .turns[1]
                .answer,
            "api/model-a"
        );
        assert_eq!(
            assistant
                .submit_model(grant(&assistant, owner), select("api/model-a"))
                .await?
                .turns
                .len(),
            2
        );
        assert!(
            assistant
                .submit_model(grant(&assistant, owner), select("api/model-b"))
                .await
                .is_err()
        );
        assert_eq!(model.0.load(Ordering::SeqCst), 2);
        assert!(
            assistant
                .status(grant(&assistant, other))
                .await?
                .turns
                .is_empty()
        );
        assert!(
            !std::fs::read(root.join(CloudAssistant::path(&owner)))?
                .windows("Private message".len())
                .any(|window| window == b"Private message")
        );
        assert_eq!(
            assistant.revoke(grant(&assistant, owner)).await?.status,
            CloudAssistantStatus::Revoked
        );
        drop(assistant);

        let assistant = open()?;
        let revoked = assistant.provision(grant(&assistant, owner)).await?;
        assert_eq!(revoked.status, CloudAssistantStatus::Revoked);
        assert!(revoked.turns.is_empty());
        assert!(matches!(
            assistant.submit(grant(&assistant, owner), submit()).await,
            Err(HostError::Revoked)
        ));
        assert_eq!(
            assistant.status(grant(&assistant, other)).await?.status,
            CloudAssistantStatus::Unprovisioned
        );
        assert_eq!(model.0.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
