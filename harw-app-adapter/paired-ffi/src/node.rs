//! Rust-only composition for an already enrolled app. No second session,
//! transport, signer or raw SessionPort is constructed by this module.
use super::*;
use registry::{ApprovedAction, BoundDecision, CallerRegistry};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use harwness_sdk::{RemoteHarwness, RemoteSource};
use harw_types::TurnId;
use harw_secrets::DekWrapper;
use std::{collections::BTreeMap, path::PathBuf, sync::RwLock,
          time::{Duration, Instant, SystemTime}};

type Keys = Arc<dyn DekWrapper + Send + Sync>;

/// Trusted native snapshot after membership and installation verification.
/// Never populate from Android arguments, model output or a peer label.
#[derive(Clone, PartialEq, Eq)]
pub struct Installation {
    pub partition: [u8; 32],
    pub installation_key: [u8; 32],
    pub signer: [u8; 32],
    pub device: String,
    pub tenant: String,
    pub profile: String,
    pub gateway: String,
    pub gateway_key: [u8; 32],
    pub membership_revision: u64,
    pub host_epoch: u64,
}

pub struct Custody {
    pub directory: PathBuf,
    pub intent: Keys,
    pub recipient: Keys,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Issued {
    pub installation: Installation,
    pub job: WorkId,
    pub session: SessionId,
    pub generation: u32,
    /// Exact Issuer::issue return value. Never hash a reserialized permit.
    pub binding: [u8; 32],
    pub expires: SystemTime,
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct JobPermissions {
    pub result: bool,
    pub resolve: bool,
    pub pause: bool,
    pub resume: bool,
    pub cancel: bool,
    pub recipient: [u8; 32],
    /// Set only after the native compiler checks a single literal slot.
    /// Keep absent for protected inline groups and multi-slot projections.
    pub single_literal_slot: Option<u64>,
}

pub(super) struct Lease {
    port: Arc<PairedAppPort>,
    pub(super) cancel: CancellationToken,
    pub(super) deadline: Instant,
    expires: SystemTime,
    parent: Option<Arc<Lease>>,
}
impl Lease {
    pub(super) fn for_port(&self, port: &PairedAppPort) -> bool {
        std::ptr::eq(self.port.as_ref(), port) && self.current()
    }
}
impl CurrentGrant for Lease {
    fn current(&self) -> bool {
        !self.cancel.is_cancelled() && self.port.current().is_ok()
            && Instant::now() < self.deadline && SystemTime::now() < self.expires
            && self.parent.as_ref().is_none_or(|p| p.current()) && !self.cancel.is_cancelled()
    }
}
struct Entry {
    approval: Approval,
    lease: Arc<Lease>,
    generation: u32,
    // A conflicting confirmation invalidates every derived reader.
    confirmed: Option<(TurnId, Cursor, Cursor)>,
}

/// Targets expected on this exact carrier. This list conveys no rights.
#[derive(PartialEq, Eq)]
pub struct ReviewTarget {
    pub job: WorkId,
    pub session: SessionId,
    pub generation: u32,
}

impl ReviewTarget {
    pub(super) fn matches(&self, issued: &Issued) -> bool {
        self.job == issued.job && self.session == issued.session
            && self.generation == issued.generation
    }
}

/// Native SDK owner supplies its existing runtime and visit stop token.
/// The registry must be scoped to this same visit and retired on replacement.
pub struct SdkReview {
    pub registry: Arc<CallerRegistry>,
    pub runtime: Handle,
    pub stop: CancellationToken,
    pub targets: Vec<ReviewTarget>,
}

struct PinnedSdk {
    client: Arc<RemoteHarwness>,
    registry: Arc<CallerRegistry>,
    runtime: Handle,
    stop: CancellationToken,
    targets: Vec<(ReviewTarget, Arc<harwness_sdk::PairedAppPort>)>,
}

enum Client { Sdk(PinnedSdk), Mobile(Arc<MobileVisit>) }
pub enum Origin<'a> { Sdk(&'a RemoteSource), Mobile(&'a Arc<MobileVisit>) }
impl<'a> From<&'a RemoteSource> for Origin<'a> {
    fn from(value: &'a RemoteSource) -> Self { Self::Sdk(value) }
}
impl<'a> From<&'a Arc<MobileVisit>> for Origin<'a> {
    fn from(value: &'a Arc<MobileVisit>) -> Self { Self::Mobile(value) }
}

pub struct NodeEnrollment {
    client: Client,
    installation: Installation,
    custody: Custody,
    stop: CancellationToken,
    entries: RwLock<BTreeMap<u64, Entry>>,
}

pub(super) fn recipient(wrapper: &dyn DekWrapper) -> Option<[u8; 32]> {
    let bytes = serde_json::to_vec(&(wrapper.profile_id(), wrapper.key_id(),
        wrapper.key_generation())).ok()?;
    Some(blake3::derive_key("harwness.app-adapter.recipient.v1", &bytes))
}

impl NodeEnrollment {
    /// Burn one registration inside the existing encrypted intent. The
    /// SDK must also hold the independent owner selection. A lost reply
    /// or revocation after the write cannot re-arm the registration.
    #[cfg(feature = "companion")]
    pub fn claim_series_page(&self, reference: u64, expected: &registry::Decision) -> bool {
        if !self.current_series_page(reference, expected) { return false; }
        let (vault, lease) = {
            let Ok(entries) = self.entries.try_read() else { return false; };
            let Some(entry) = entries.get(&reference) else { return false; };
            let Some(vault) = &entry.approval.vault else { return false; };
            if entry.approval.binding != expected.issued.binding { return false; }
            (vault.clone(), entry.lease.clone())
        };
        vault.claim_series(lease.as_ref()) && self.current_series_page(reference, expected)
    }

    /// Narrow native guard. Re-open the exact enrolled page lease without
    /// consuming, arming or restoring an operation. Never hold the entries
    /// lock across a foreground capture or owner callback.
    #[cfg(feature = "companion")]
    pub fn current_series_page(&self, reference: u64, expected: &registry::Decision) -> bool {
        let Client::Mobile(visit) = &self.client else { return false; };
        let ApprovedAction::Job { first_issue: true, rights: grant, page: Some(page) } =
            &expected.action else { return false; };
        let issued = &expected.issued;
        if reference == 0 || self.stop.is_cancelled() || !grant.resolve || !grant.result
            || grant.single_literal_slot.is_some() || !page.valid()
            || issued.installation != self.installation { return false; }
        let (lease, capture) = {
            let Ok(entries) = self.entries.try_read() else { return false; };
            let Some(entry) = entries.get(&reference) else { return false; };
            let a = &entry.approval;
            let Target::Job { job, rights } = &a.target else { return false; };
            let Some(p) = &rights.page else { return false; };
            if a.restore_only || a.binding != issued.binding || entry.generation != issued.generation
                || job != &issued.job || rights.recipient_pin != Some(grant.recipient)
                || rights.resolve.is_none() || rights.result.is_none() || rights.submit.is_none()
                || p.binding != issued.binding || &p.reviewed != page { return false; }
            (entry.lease.clone(), p.clone())
        };
        lease.current() && capture.current()
            && visit.registry.lookup(&issued.binding).as_ref() == Some(expected)
            && lease.current() && !self.stop.is_cancelled()
    }

    /// Call BEFORE owner review. Never acquire a new port from the renewal
    /// channel while consuming a decision. This method sends no request.
    pub fn from_existing(client: Arc<RemoteHarwness>, installation: Installation,
                         custody: Custody, review: SdkReview) -> Option<Arc<Self>> {
        let s = client.source();
        let i = &installation;
        if s.is_local() || s.node_id() != Some(i.gateway.as_str())
            || s.key_fingerprint() != Some(&i.gateway_key)
        { return None; }
        let SdkReview { registry, runtime, stop, targets } = review;
        if !registry.dedicated_installation(i) || !registry.matches_keys(&custody)
            || stop.is_cancelled() || !(1..=1024).contains(&targets.len()) {
            return None;
        }
        let mut pinned: Vec<(ReviewTarget, Arc<harwness_sdk::PairedAppPort>)> =
            Vec::with_capacity(targets.len());
        for target in targets {
            if pinned.iter().any(|(prior, _)| prior == &target) { return None; }
            let port = client.paired_app_port(target.job.clone(), target.session.clone());
            pinned.push((target, Arc::new(port)));
        }
        // Reject rollover even if it happened between two individual pins.
        if pinned.iter().any(|(_, port)| port.current().is_err()) || stop.is_cancelled() {
            return None;
        }
        Self::bind(Client::Sdk(PinnedSdk { client, registry, runtime, stop, targets: pinned }),
            installation, custody)
    }

    /// Called only by the native owner under its current-link guard.
    pub fn from_mobile(visit: Arc<MobileVisit>, installation: Installation,
                       custody: Custody) -> Option<Arc<Self>> {
        if !visit.matches(&installation) || !visit.registry.matches_keys(&custody) { return None; }
        Self::bind(Client::Mobile(visit), installation, custody)
    }

    fn bind(client: Client, installation: Installation, custody: Custody) -> Option<Arc<Self>> {
        let i = &installation;
        if [i.partition, i.installation_key, i.signer, i.gateway_key].contains(&[0; 32])
            || [i.device.as_str(), i.tenant.as_str(), i.profile.as_str()].iter().any(|v| v.trim().is_empty())
            || i.membership_revision == 0 || i.host_epoch == 0
            || recipient(custody.intent.as_ref())? == recipient(custody.recipient.as_ref())? {
            return None;
        }
        Some(Arc::new(Self { client, installation, custody,
            stop: CancellationToken::new(), entries: RwLock::new(BTreeMap::new()) }))
    }

    pub fn install(self: &Arc<Self>) -> bool {
        registration::install_native_owner(self.clone())
    }

    /// Call from the native connection, membership, package, enrollment and
    /// key-rotation observers before publishing the replacement.
    pub fn disconnect(&self) {
        self.stop.cancel();
        if let Ok(mut entries) = self.entries.write() { entries.clear(); }
    }

    pub fn revoke(&self, reference: u64) {
        let Ok(entries) = self.entries.read() else {
            self.stop.cancel();
            return;
        };
        let cancellation = entries.get(&reference).map(|entry| entry.lease.cancel.clone());
        drop(entries);
        if let Some(token) = cancellation { token.cancel(); }
    }

    fn lease<'a>(&self, source: impl Into<Origin<'a>>, issued: &Issued,
                 action: ApprovedAction) -> Option<Arc<Lease>> {
        let ttl = issued.expires.duration_since(SystemTime::now()).ok()?;
        if issued.installation != self.installation
            || issued.binding == [0; 32] || ttl.is_zero() || ttl > Duration::from_secs(900)
            || self.stop.is_cancelled() { return None; }
        let port = Arc::new(match (&self.client, source.into()) {
            (Client::Sdk(sdk), Origin::Sdk(s)) if sdk.client.source() == s => {
                let (_, pinned) = sdk.targets.iter().find(|(target, _)| target.matches(issued))?;
                PairedAppPort::Sdk(pinned.clone(), BoundDecision::pin(&sdk.registry, issued, action)?,
                    sdk.runtime.clone(), sdk.stop.clone())
            }
            (Client::Mobile(v), Origin::Mobile(s)) if Arc::ptr_eq(v, s) && v.matches(&self.installation) =>
                PairedAppPort::Mobile(v.clone(), issued.job.clone(), issued.session.clone(),
                    BoundDecision::pin(&v.registry, issued, action)?),
            _ => return None,
        });
        port.current().ok()?;
        Some(Arc::new(Lease { port, cancel: self.stop.child_token(),
            deadline: Instant::now().checked_add(ttl)?, expires: issued.expires, parent: None }))
    }

    fn insert(&self, reference: u64, issued: &Issued, lease: Arc<Lease>, target: Target,
              restore_only: bool) -> bool {
        if reference == 0 || !lease.current() { return false; }
        let Ok(entries) = self.entries.read() else { return false; };
        if entries.len() >= 1024 || entries.contains_key(&reference) { return false; }
        drop(entries);
        // Only native issuance can initialize intent custody. A foreign
        // lookup cannot recreate a deleted file or upgrade a restored grant.
        let (operation, kind, slot) = match &target {
            Target::Job { job, rights } => (job.as_str().to_owned(), 1, rights.literal_slot),
            Target::ChatSend { session, key, .. } =>
                (format!("{}:{}:{}", session.as_str().len(), session.as_str(), key), 2, None),
            Target::ChatRead { .. } => return false,
        };
        let Some(vault) = Vault::open(&self.custody.directory, self.custody.intent.clone(),
                self.installation.partition, operation, issued.binding, kind, slot,
                match &target {
                    Target::Job { rights, .. } => rights.page.as_ref().map(|p| p.reviewed.clone()),
                    _ => None,
                }, !restore_only, lease.as_ref()) else { return false; };
        let vault = Some(Arc::new(vault));
        let port = Arc::clone(&lease.port);
        let approval = Approval { port, grant: lease.clone(), binding: issued.binding,
            vault, restore_only, target };
        let Ok(mut entries) = self.entries.write() else { return false; };
        if !lease.current() || entries.len() >= 1024 || entries.contains_key(&reference) { return false; }
        entries.insert(reference, Entry { approval, lease, generation: issued.generation, confirmed: None });
        true
    }

    /// Resolve authenticated native state. The handle never chooses authority,
    /// custody mode, route, recipient, job, session, or chat correlation.
    pub fn admit_mobile(&self, reference: u64, binding: &[u8; 32],
        observe: Option<ObservePage>) -> bool {
        let Client::Mobile(visit) = &self.client else { return false; };
        let Some(decision) = visit.registry.lookup(binding) else { return false; };
        let issued = &decision.issued;
        match (decision.action, observe) {
            (ApprovedAction::Job { first_issue, rights, page: Some(page) }, Some(observer)) => {
                let Some(approval) = PageApproval::from_observer(issued.binding, page, observer)
                    else { return false; };
                self.bind_job(visit, reference, issued, rights, Some(Arc::new(approval)), !first_issue)
            }
            (ApprovedAction::Job { first_issue, rights, page: None }, None) =>
                self.bind_job(visit, reference, issued, rights, None, !first_issue),
            (ApprovedAction::Message { first_issue, head, key, .. }, None) =>
                self.bind_message(visit, reference, issued, head, key, !first_issue),
            (ApprovedAction::Response(evidence), None) =>
                self.register_response(visit, reference, issued, evidence),
            _ => false,
        }
    }

    /// The mounted server requires submit, status and result for publication.
    pub fn register_job<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                        issued: &Issued, rights: JobPermissions) -> bool {
        self.bind_job(source, reference, issued, rights, None, false)
    }

    /// Requires fresh authenticated owner evidence for an existing operation.
    /// The original send can never be repeated through this registration.
    pub fn restore_job<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                            issued: &Issued, rights: JobPermissions) -> bool {
        self.bind_job(source, reference, issued, rights, None, true)
    }

    /// Use only for an authenticated first_issue page decision.
    pub fn register_page<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
        issued: &Issued, rights: JobPermissions, page: PageApproval) -> bool {
        self.bind_job(source, reference, issued, rights, Some(Arc::new(page)), false)
    }

    /// Including a retry after uncertain issuance. Never recreate missing custody.
    pub fn restore_page<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
        issued: &Issued, rights: JobPermissions, page: PageApproval) -> bool {
        self.bind_job(source, reference, issued, rights, Some(Arc::new(page)), true)
    }

    fn bind_job<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                    issued: &Issued, rights: JobPermissions,
                    page: Option<Arc<PageApproval>>, restore_only: bool) -> bool {
        let Some(lease) = self.lease(source, issued, ApprovedAction::Job {
            first_issue: !restore_only, rights: rights.clone(), page: page.as_ref().map(|p| p.reviewed.clone()),
        }) else { return false; };
        if !rights.result || rights.recipient == [0; 32] || rights.single_literal_slot == Some(0)
            || recipient(self.custody.recipient.as_ref()) != Some(rights.recipient) { return false; }
        let right = |enabled: bool| -> Option<Arc<dyn CurrentGrant>> {
            if enabled { Some(lease.clone()) } else { None }
        };
        let resolve = rights.resolve;
        if resolve != (rights.single_literal_slot.is_some() || page.is_some())
            || page.as_ref().is_some_and(|p| rights.single_literal_slot.is_some()
                || p.binding != issued.binding || !p.current()) { return false; }
        let rights = JobRights {
            page,
            literal_slot: rights.single_literal_slot.filter(|id| *id != 0),
            submit: right(!restore_only), status: right(true), result: right(rights.result),
            resolve: right(resolve), pause: right(rights.pause),
            resume: right(rights.resume), cancel: right(rights.cancel),
            recipient_pin: Some(rights.recipient),
            recipient: resolve.then(|| self.custody.recipient.clone()),
        };
        self.insert(reference, issued, lease, Target::Job { job: issued.job.clone(), rights }, restore_only)
    }

    /// Separate native chat approval, never derived from job rights.
    pub fn register_message<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                            issued: &Issued, head: Cursor, key: String) -> bool {
        self.bind_message(source, reference, issued, head, key, false)
    }

    /// Requires fresh authenticated owner evidence for an existing operation.
    /// The original send can never be repeated through this registration.
    pub fn restore_message<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                            issued: &Issued, head: Cursor, key: String) -> bool {
        self.bind_message(source, reference, issued, head, key, true)
    }

    fn bind_message<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                    issued: &Issued, head: Cursor, key: String, restore_only: bool) -> bool {
        let registry = match &self.client {
            Client::Sdk(sdk) => &sdk.registry,
            Client::Mobile(visit) => &visit.registry,
        };
        let Some(decision) = registry.lookup(&issued.binding) else { return false; };
        let ApprovedAction::Message { first_issue, head: approved_head,
            key: approved_key, approved_text } = &decision.action else { return false; };
        if &decision.issued != issued || *first_issue == restore_only || *approved_text == [0; 32]
            || *approved_head != head || approved_key != &key || head.live != 0
            || head.generation != issued.generation || key.trim().is_empty() || key.len() > 128 {
            return false;
        }
        let Some(lease) = self.lease(source, issued, decision.action) else { return false; };
        self.insert(reference, issued, lease, Target::ChatSend {
            session: issued.session.clone(), head, key,
        }, restore_only)
    }

    /// Native ledger handoff only. A submit acknowledgment, queue position
    /// or message text cannot establish the message-key to turn mapping.
    pub fn register_response<'a>(&self, source: impl Into<Origin<'a>>, reference: u64,
                             read: &Issued, evidence: ConfirmedTurn) -> bool {
        let Some(mut lease) = self.lease(source, read, ApprovedAction::Response(evidence.clone())) else { return false; };
        let ConfirmedTurn { message_reference, send_binding, message_key, turn,
            after, before } = evidence;
        if reference == 0 || after.live != 0 || before.live != 0 || before.durable <= after.durable
            || after.generation != read.generation || before.generation != read.generation {
            return false;
        }
        let (approval, parent) = {
            let Ok(entries) = self.entries.read() else { return false; };
            if entries.len() >= 1024 || entries.contains_key(&reference) { return false; }
            let Some(entry) = entries.get(&message_reference) else { return false; };
            if entry.generation != read.generation || entry.approval.binding != send_binding
                || !entry.lease.current() || send_binding == read.binding { return false; }
            (entry.approval.clone(), entry.lease.clone())
        };
        let Target::ChatSend { session, head, key } = approval.target else { return false; };
        if session != read.session || key != message_key || head != after { return false; }
        let Some(vault) = approval.vault else { return false; };
        // Persist a one-to-one mapping across reconnects. A conflicting
        // mapping must never authorize reading a different conversation.
        let Ok(bytes) = serde_json::to_vec(&(&session, &turn, after, before, send_binding))
            else { return false; };
        let stamp = blake3::derive_key("harwness.app-adapter.turn.v1", &bytes);
        let Some(child) = Arc::get_mut(&mut lease) else { return false; };
        child.cancel = parent.cancel.child_token();
        child.deadline = child.deadline.min(parent.deadline);
        child.parent = Some(parent.clone());

        // The encrypted record is authoritative across reconnects. Never
        // promote an uncertain write or a locally inferred turn. Re-reading a
        // matching stamp permits a retry of publication, never a second send.
        let Some(prior) = vault.read() else { return false; };
        if !prior.sent || !lease.current() { return false; }
        if prior.turn.is_some_and(|v| v != stamp) {
            parent.cancel.cancel();
            return false;
        }
        if prior.turn.is_none() && !vault.change(lease.as_ref(), |state| {
            if !state.sent || state.turn.is_some_and(|v| v != stamp) { return false; }
            state.turn = Some(stamp);
            true
        }) {
            if vault.read().is_some_and(|s| s.turn.is_some_and(|v| v != stamp)) {
                parent.cancel.cancel();
            }
            return false;
        }
        let Some(saved) = vault.read() else { return false; };
        if saved.turn.is_some_and(|v| v != stamp) {
            parent.cancel.cancel();
            return false;
        }
        if !saved.sent || saved.turn != Some(stamp) || !lease.current() { return false; }

        let approval = Approval {
            port: lease.port.clone(), grant: lease.clone(), binding: read.binding,
            vault: None, restore_only: true,
            target: Target::ChatRead { session, turn: turn.clone(), after, before },
        };
        // Commit both in-memory facts under one lock. A full table, a
        // conflicting handle or a revoked lease must not consume confirmation.
        let Ok(mut entries) = self.entries.write() else { return false; };
        if entries.len() >= 1024 || entries.contains_key(&reference) || !lease.current() {
            return false;
        }
        let Some(entry) = entries.get_mut(&message_reference) else { return false; };
        if !Arc::ptr_eq(&entry.lease, &parent) { return false; }
        if let Some(bound) = &entry.confirmed {
            let conflict = bound != &(turn.clone(), after, before);
            drop(entries);
            if conflict { parent.cancel.cancel(); }
            return false;
        }
        entry.confirmed = Some((turn, after, before));
        entries.insert(reference, Entry { approval, lease, generation: read.generation, confirmed: None });
        true
    }
}

/// Provided by the trusted authenticated session observer, never UniFFI.
/// Withhold registration when the owner has no exact durable correlation.
#[derive(Clone, PartialEq, Eq)]
pub struct ConfirmedTurn {
    pub message_reference: u64,
    pub send_binding: [u8; 32],
    pub message_key: String,
    /// Exact history ItemAdded ID attested by the owner for this message.
    /// A live turn ID, latest frame or guessed replay sequence is insufficient.
    pub turn: TurnId,
    pub after: Cursor,
    pub before: Cursor,
}

impl Enrollment for NodeEnrollment {
    fn resolve(&self, reference: u64, _restore: bool) -> Option<Approval> {
        let guard = self.entries.read().ok()?;
        let entry = guard.get(&reference)?;
        entry.lease.current().then(|| entry.approval.clone())
    }
    fn invalidate(&self) { self.disconnect(); }
}
