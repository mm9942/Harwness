//! Native installation association. There is deliberately no deserializer,
//! foreign constructor, credential forwarding or app-supplied approval.
use super::*;
use harw_node_transport::{LocalNode, node_key_fingerprint};
use harw_protocol::app_adapter::page::PageProjection;
use harw_types::NodeId;
use node::{ConfirmedTurn, Custody, Installation, Issued, JobPermissions};

/// Obtained from the OS at authenticated ingress, before clearing Binder
/// identity. The package owner rejects shared UIDs and historical signers.
/// Never obtain UID or certificate from extras or a package self-report.
#[derive(Clone, PartialEq, Eq)]
pub struct AndroidCaller {
    pub uid: u32,
    pub android_user: u32,
    pub package: String,
    pub instance: [u8; 32],
    pub current_certificate: [u8; 32],
}

/// Pinned by the native enrollment owner, separately from current OS facts.
/// installation.signer is the independently approved signing lineage.
#[derive(Clone, PartialEq, Eq)]
pub struct Association {
    pub caller: AndroidCaller,
    pub installation: Installation,
    pub member_node: NodeId,
    pub member_key: [u8; 32],
    pub user: String,
    pub revision: u64,
    pub intent_pin: [u8; 32],
    pub recipient_pin: [u8; 32],
}

#[derive(Clone, PartialEq, Eq)]
pub enum ApprovedAction {
    Job { first_issue: bool, rights: JobPermissions, page: Option<PageProjection> },
    /// Exact BLAKE3 commitment of the UTF-8 bytes approved and armed by
    /// AppJobVisit::observe_chat. Native decision only, never a foreign field.
    Message { first_issue: bool, head: Cursor, key: String, approved_text: [u8; 32] },
    Response(ConfirmedTurn),
}

/// One immutable decision read from authenticated owner state. A retry or
/// restoration must have first_issue=false even after a lost acknowledgement.
#[derive(Clone, PartialEq, Eq)]
pub struct Decision {
    pub association: Association,
    pub issued: Issued,
    pub action: ApprovedAction,
}

pub struct CallerRegistry {
    #[cfg(feature = "companion")]
    pub(super) companion: std::sync::OnceLock<companion::Attribution>,
    pinned: Association,
    // These callbacks read current owner state without blocking or re-entering
    // the adapter. Missing state, contention and revocation deny the operation.
    inspect: Box<dyn Fn() -> Option<AndroidCaller> + Send + Sync>,
    membership: Box<dyn Fn() -> Option<Association> + Send + Sync>,
    decision: Box<dyn Fn(&[u8; 32]) -> Option<Decision> + Send + Sync>,
    retired: AtomicBool,
}

impl CallerRegistry {
    /// Bind exactly one reviewed installation to its carrier and key roles.
    /// The association remains local. A distinct companion key can be
    /// registered but cannot dispatch over the dedicated-peer protocol.
    pub fn bind(local: &LocalNode, custody: &Custody,
        inspect: impl Fn() -> Option<AndroidCaller> + Send + Sync + 'static,
        membership: impl Fn() -> Option<Association> + Send + Sync + 'static,
        decision: impl Fn(&[u8; 32]) -> Option<Decision> + Send + Sync + 'static,
    ) -> Option<Arc<Self>> {
        let pinned = membership()?;
        let i = &pinned.installation;
        if pinned.member_node != *local.node_id()
            || pinned.member_key != node_key_fingerprint(&local.identity.public_key)?
            || pinned.member_key == i.gateway_key || i.installation_key == i.gateway_key
            || pinned.revision == 0 || i.membership_revision == 0 || i.host_epoch == 0
            || pinned.user.trim().is_empty() || pinned.caller.uid == 0
            || pinned.caller.package.trim().is_empty()
            || [pinned.caller.instance, pinned.caller.current_certificate, i.signer,
                i.partition, i.installation_key, i.gateway_key].contains(&[0; 32])
            || inspect()? != pinned.caller
        { return None; }
        let registry = Arc::new(Self {
            #[cfg(feature = "companion")]
            companion: std::sync::OnceLock::new(),
            pinned, inspect: Box::new(inspect),
            membership: Box::new(membership), decision: Box::new(decision),
            retired: AtomicBool::new(false) });
        (registry.matches_keys(custody) && registry.current()).then_some(registry)
    }

    /// Only the native installation owner supplies this service. A new service
    /// needs a new registry, fresh enrollment evidence and fresh approval.
    #[cfg(feature = "companion")]
    pub fn attach_companion(&self, service: Arc<dyn companion::InstallationService>) -> bool {
        self.current() && self.pinned.companion_commitment().is_some()
            && self.companion.set(companion::Attribution::new(service)).is_ok()
    }

    #[cfg(feature = "companion")]
    pub(super) fn offer_association(&self)->Option<&Association>{
        self.current().then_some(&self.pinned)
    }

    pub fn retire(&self) { self.retired.store(true, Ordering::Release); }

    pub fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        if (self.inspect)().as_ref() != Some(&self.pinned.caller)
            || (self.membership)().as_ref() != Some(&self.pinned)
        {
            self.retire();
            return false;
        }
        !self.retired.load(Ordering::Acquire)
    }

    /// Native installer only. Re-read both the live registry and the
    /// independent companion attachment. Never upgrade dedicated, restored,
    /// chat or single-literal grants to a reviewed foreground page.
    #[cfg(feature = "companion")]
    pub fn reviewed_page(&self, binding: &[u8; 32])
        -> Option<companion::Attachment>
    {
        if self.pinned.member_key == self.pinned.installation.installation_key { return None; }
        let d = self.lookup(binding)?;
        let ApprovedAction::Job { first_issue: true, rights, page: Some(page) } = &d.action
            else { return None; };
        if !rights.result || !rights.resolve || rights.single_literal_slot.is_some()
            || !page.valid() { return None; }
        let a = self.companion.get()?.attachment(&d)?;
        (self.current() && d.issued.expires > std::time::SystemTime::now()).then_some(a)
    }

    pub(super) fn matches_keys(&self, custody: &Custody) -> bool {
        custody.intent.key_id() != custody.recipient.key_id()
            && self.pinned.intent_pin != self.pinned.recipient_pin
            && node::recipient(custody.intent.as_ref()) == Some(self.pinned.intent_pin)
            && node::recipient(custody.recipient.as_ref()) == Some(self.pinned.recipient_pin)
    }

    pub(super) fn dedicated_installation(&self, i: &Installation) -> bool {
        self.current() && &self.pinned.installation == i && self.pinned.member_key == i.installation_key
    }

    pub(super) fn permits_mobile(&self, i: &Installation, local: &LocalNode) -> bool {
        if !self.current() || &self.pinned.installation != i
            || local.node_id() != &self.pinned.member_node
            || node_key_fingerprint(&local.identity.public_key) != Some(self.pinned.member_key) {
            return false;
        }
        if self.dedicated_installation(i) { return true; }
        #[cfg(feature = "companion")]
        if self.companion.get().is_some() { return true; }
        false
    }

    pub(super) fn lookup(&self, binding: &[u8; 32]) -> Option<Decision> {
        if !self.current() || *binding == [0; 32] { return None; }
        let d = (self.decision)(binding)?;
        if d.association != self.pinned || d.issued.installation != self.pinned.installation
            || d.issued.binding != *binding || d.issued.expires <= std::time::SystemTime::now()
            || matches!(&d.action, ApprovedAction::Job { rights, .. }
                if rights.recipient != self.pinned.recipient_pin)
            || !self.current() { return None; }
        if self.pinned.member_key != self.pinned.installation.installation_key {
            #[cfg(not(feature = "companion"))]
            return None;
            #[cfg(feature = "companion")]
            if !self.companion.get()?.matches(&d) || !self.current() { return None; }
        }
        Some(d)
    }
}

impl ApprovedAction {
    fn authorizes_message(&self, head: &Cursor, key: &str, text: &str) -> bool {
        matches!(self, Self::Message { first_issue: true, head: approved_head,
            key: approved_key, approved_text }
            if approved_head == head && head.live == 0 && approved_key.as_str() == key
                && !text.trim().is_empty() && text.len() <= 16_384
                && *approved_text != [0; 32] && blake3::hash(text.as_bytes()).as_bytes() == approved_text)
    }
}

pub(super) struct BoundDecision {
    registry: Arc<CallerRegistry>,
    expected: Decision,
    revoked: AtomicBool,
}

impl BoundDecision {
    #[cfg(feature = "companion")]
    pub(super) fn expected(&self) -> &Decision { &self.expected }

    pub(super) fn pin(registry: &Arc<CallerRegistry>, issued: &Issued,
                      action: ApprovedAction) -> Option<Self> {
        let expected = registry.lookup(&issued.binding)?;
        if &expected.issued != issued || expected.action != action { return None; }
        Some(Self { registry: registry.clone(), expected, revoked: AtomicBool::new(false) })
    }

    pub(super) fn permits_message(&self, session: &SessionId, head: &Cursor,
        key: &str, text: &str) -> bool {
        &self.expected.issued.session == session && self.expected.issued.generation == head.generation
            && self.expected.action.authorizes_message(head, key, text) && self.current()
    }

    pub(super) fn current(&self) -> bool {
        if self.revoked.load(Ordering::Acquire) { return false; }
        if self.registry.lookup(&self.expected.issued.binding).as_ref() != Some(&self.expected) {
            self.revoked.store(true, Ordering::Release);
            return false;
        }
        !self.revoked.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn chat_uses_exact_reviewed_bytes_and_first_issue_only() {
        let head = Cursor { generation: 1, durable: 7, live: 0 };
        let approve = |first_issue| ApprovedAction::Message {
            first_issue, head, key: "synthetic".to_owned(),
            approved_text: *blake3::hash("Grün".as_bytes()).as_bytes(),
        };
        let send = approve(true);
        assert!(send.authorizes_message(&head, "synthetic", "Grün"));
        assert!(!send.authorizes_message(&head, "synthetic", "Grün "));
        assert!(!send.authorizes_message(&head, "synthetic", "Gru\u{308}n"));
        assert!(!send.authorizes_message(&head, "other", "Grün"));
        assert!(!send.authorizes_message(&Cursor { durable: 8, ..head }, "synthetic", "Grün"));
        assert!(!approve(false).authorizes_message(&head, "synthetic", "Grün"));
    }

    fn association() -> Association {
        Association {
            caller: AndroidCaller {
                uid: 10345, android_user: 0, package: "example.synthetic".into(),
                instance: [2; 32], current_certificate: [3; 32],
            },
            installation: Installation {
                partition: [4; 32], installation_key: [5; 32], signer: [6; 32],
                device: "device".into(), tenant: "tenant".into(), profile: "profile".into(),
                gateway: "gateway".into(), gateway_key: [7; 32],
                membership_revision: 10, host_epoch: 2,
            },
            member_node: NodeId::try_from_str("enrolled-node").unwrap(), member_key: [5; 32],
            user: "owner".into(), revision: 1, intent_pin: [8; 32], recipient_pin: [9; 32],
        }
    }

    fn registry(f: impl Fn(&[u8; 32]) -> Option<Decision> + Send + Sync + 'static) -> Arc<CallerRegistry> {
        Arc::new(CallerRegistry {
            #[cfg(feature = "companion")]
            companion: std::sync::OnceLock::new(),
            pinned: association(), inspect: Box::new(|| Some(association().caller)),
            membership: Box::new(|| Some(association())), decision: Box::new(f),
            retired: AtomicBool::new(false),
        })
    }

    #[cfg(feature = "companion")]
    #[test]
    fn series_reviewed_page_needs_live_independent_attachment_and_fresh_rights() {
        use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, PqdsaKeyPair};
        use harw_node_transport::SignFuture;
        use harw_protocol::app_adapter::page::source_digest;

        struct Installer(Decision, Vec<u8>, Arc<AtomicBool>);
        impl companion::InstallationService for Installer {
            fn current(&self, binding: &[u8; 32]) -> Option<companion::Attachment> {
                if self.2.load(Ordering::Acquire) || binding != &self.0.issued.binding {
                    return None;
                }
                Some(companion::Attachment {
                    association: self.0.association.companion_commitment()?,
                    decision: self.0.clone(), public_key: self.1.clone(),
                })
            }
            fn sign<'a>(&'a self, _: &'a companion::InstallationChallenge<'a>) -> SignFuture<'a> {
                panic!("registration must never sign")
            }
        }

        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[23; 32]).unwrap();
        let public = key.public_key().as_ref().to_vec();
        let mut member = association();
        member.installation.installation_key = node_key_fingerprint(&public).unwrap();
        let binding = [12; 32];
        let page = PageProjection {
            document: 4, revision: 8, slot_ids: vec![9, 2],
            originals: source_digest(4, 8, [(9, "A"), (2, "B")]).unwrap(),
            manifest: [1; 32], source_hash: [2; 32], protected_group: [3; 32],
            input: [4; 32], projection: [5; 32], route: [6; 32],
        };
        let expected = Decision {
            association: member.clone(),
            issued: Issued { installation: member.installation.clone(), job: WorkId::new(),
                session: SessionId::new(), generation: 1, binding,
                expires: SystemTime::now() + Duration::from_secs(60) },
            action: ApprovedAction::Job { first_issue: true, page: Some(page),
                rights: JobPermissions { result: true, resolve: true,
                    recipient: member.recipient_pin, ..Default::default() } },
        };
        let revoked = Arc::new(AtomicBool::new(false));
        let make = |decision: Decision, attached: Decision| {
            let membership = member.clone();
            let mut source = registry(move |_| Some(decision.clone()));
            let raw = Arc::get_mut(&mut source).unwrap();
            raw.pinned = member.clone();
            raw.membership = Box::new(move || Some(membership.clone()));
            assert!(source.reviewed_page(&binding).is_none());
            assert!(source.attach_companion(Arc::new(Installer(
                attached, public.clone(), revoked.clone(),
            ))));
            source
        };

        let mut restored = expected.clone();
        if let ApprovedAction::Job { first_issue, .. } = &mut restored.action { *first_issue = false; }
        assert!(make(restored.clone(), restored).reviewed_page(&binding).is_none());
        let mut replaced = expected.clone();
        replaced.issued.session = SessionId::new();
        assert!(make(expected.clone(), replaced).reviewed_page(&binding).is_none());
        let source = make(expected.clone(), expected.clone());
        assert!(source.reviewed_page(&binding).is_some_and(|a| a.decision == expected));
        assert!(source.reviewed_page(&[13; 32]).is_none());
        revoked.store(true, Ordering::Release);
        assert!(source.reviewed_page(&binding).is_none());
        source.retire();
        revoked.store(false, Ordering::Release);
        assert!(source.reviewed_page(&binding).is_none());
    }

    #[test]
    fn current_certificate_change_revokes_even_with_same_lineage() {
        let mut registry = registry(|_| None);
        let owner = Arc::get_mut(&mut registry).unwrap();
        assert!(owner.current());
        owner.inspect = Box::new(|| {
            let mut caller = association().caller;
            caller.current_certificate = [11; 32];
            Some(caller)
        });
        assert!(!owner.current());
        owner.inspect = Box::new(|| Some(association().caller));
        assert!(!owner.current());
    }

    #[test]
    fn lookup_cannot_upgrade_restore_or_reuse_a_revoked_decision() {
        let issued = Issued {
            installation: association().installation, job: WorkId::new(),
            session: SessionId::new(), generation: 1, binding: [12; 32],
            expires: SystemTime::now() + Duration::from_secs(60),
        };
        let mut target = node::ReviewTarget {
            job: issued.job.clone(), session: issued.session.clone(), generation: issued.generation,
        };
        assert!(target.matches(&issued));
        target.generation += 1;
        assert!(!target.matches(&issued));
        target.generation -= 1;
        target.session = SessionId::new();
        assert!(!target.matches(&issued));
        target.session = issued.session.clone();
        target.job = WorkId::new();
        assert!(!target.matches(&issued));
        let make = |first_issue| ApprovedAction::Job { first_issue, page: None,
            rights: JobPermissions { result: true, recipient: [9; 32], ..Default::default() } };
        let decision = Decision { issued: issued.clone(), association: association(), action: make(false) };
        let revoked = Arc::new(AtomicBool::new(false));
        let flag = revoked.clone();
        let owner = registry(move |_| (!flag.load(Ordering::Acquire)).then(|| decision.clone()));
        assert!(BoundDecision::pin(&owner, &issued, make(true)).is_none());
        let grant = BoundDecision::pin(&owner, &issued, make(false)).unwrap();
        assert!(grant.current());
        revoked.store(true, Ordering::Release);
        assert!(!grant.current());
        revoked.store(false, Ordering::Release);
        assert!(!grant.current());
    }
}
