//! Decrypt-only custody of the exact recipient key before the current one.
//! It opens frames already waiting in the previous mailbox and nothing newer.

use std::{future::Future, num::NonZeroU64, pin::Pin, sync::Arc};

use harw_node_listener::internal_probe::InternalProbeIntake;
use harw_protocol::e2ee::{
    SealedControlFrame,
    child_info::{CHILD_INFO_MAX_LIFETIME_MS, SealedChildInfo},
};
use harw_session_remote::endpoint_credentials::ChildInfoTranscriptReference;
use harw_types::ContentDigest;

use super::{
    super::{ChildInfoOwner, Enrollment, Grant, Recipient, RecipientKeys, resolve_credentials},
    BrokerRecipient,
};

const REFUSED: &str = "replaced ChildInfo recipient key is not admitted";

/// The previous enrollment. `cutover_ms` and `current` come only from the
/// durable approval history and the pinned files, never from a frame.
/// `current` must turn false once that history or one of the files changes.
pub(in crate::session_listener::internal_probe) struct Replaced {
    pub(in crate::session_listener::internal_probe) grant: Grant,
    pub(in crate::session_listener::internal_probe) keys: RecipientKeys,
    pub(in crate::session_listener::internal_probe) cutover_ms: NonZeroU64,
    pub(in crate::session_listener::internal_probe) current: Box<dyn Fn() -> bool + Send + Sync>,
}

/// Fences the previous key with the current grant and its owner. The previous
/// grant names a lease that has ended and never authorizes anything itself.
pub(in crate::session_listener::internal_probe) struct ReplacedOwner<O> {
    active: Arc<Recipient<O>>,
    current: Box<dyn Fn() -> bool + Send + Sync>,
}

impl<O: ChildInfoOwner> ChildInfoOwner for ReplacedOwner<O> {
    fn is_current(&self, _: &Grant) -> bool {
        (self.current)()
            && self.active.time().is_some()
            && self.active.owner.is_current(&self.active.grant)
    }

    fn with_live_attempt<T>(&self, previous: &Grant, effect: impl FnOnce() -> T) -> Option<T> {
        if !self.is_current(previous) {
            return None;
        }
        self.active
            .owner
            .with_live_attempt(&self.active.grant, || (self.current)().then(effect))
            .flatten()
    }

    fn identify(&self, _: &Grant, info: &SealedChildInfo<'_>) -> Option<ContentDigest> {
        self.active.owner.identify(&self.active.grant, info)
    }

    fn enqueue(&self, _: &Grant, info: &SealedChildInfo<'_>, expected: ContentDigest) -> bool {
        self.active
            .owner
            .enqueue(&self.active.grant, info, expected)
    }

    fn has_committed<'a>(
        &'a self,
        _: &'a Grant,
        evidence: &'a ChildInfoTranscriptReference,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
        self.active
            .owner
            .has_committed(&self.active.grant, evidence)
    }
}

/// The last expiry a frame sealed before the cutover can have, unless the
/// previous grant ends earlier.
pub(super) fn retained_until(cutover: NonZeroU64, valid_until: NonZeroU64) -> u64 {
    cutover
        .get()
        .saturating_add(CHILD_INFO_MAX_LIFETIME_MS)
        .min(valid_until.get())
}

/// The time is read before authentication. That is safe because it can only
/// refuse a frame. Delivery verifies the signature over the same header.
pub(super) fn sealed_before(wire: &[u8], cutover: NonZeroU64) -> bool {
    SealedControlFrame::decode(wire).is_ok_and(|frame| frame.header().issued_at_ms < cutover.get())
}

fn same_endpoint(current: &Enrollment, previous: &Enrollment) -> bool {
    current.session == previous.session
        && current.node == previous.node
        && current.transport_key == previous.transport_key
}

/// Only the recipient key moves forward. The work, both endpoints, the issuer
/// and the policy stay exactly the same.
fn follows(current: &Grant, previous: &Grant) -> bool {
    let (Ok(context), Ok(previous_context)) = (
        current.context().commitment(),
        previous.context().commitment(),
    ) else {
        return false;
    };
    context != previous_context
        && current.journal != previous.journal
        && current.checkpoint_floor != previous.checkpoint_floor
        && current.deployment == previous.deployment
        && current.tenant == previous.tenant
        && current.workspace == previous.workspace
        && current.root == previous.root
        && current.work_id == previous.work_id
        && current.attempt == previous.attempt
        && current.issuer == previous.issuer
        && current.issuer_version == previous.issuer_version
        && current.policy_revision == previous.policy_revision
        && current.owner_epoch >= previous.owner_epoch
        && current.grant_revision >= previous.grant_revision
        && same_endpoint(&current.sender, &previous.sender)
        && same_endpoint(&current.recipient, &previous.recipient)
        // Receipts for the previous mailbox still need the same signing key.
        && current.recipient.signing_version == previous.recipient.signing_version
        && current.recipient.recipient_version > previous.recipient.recipient_version
        && current.recipient.revision > previous.recipient.revision
        && current.recipient.credential != previous.recipient.credential
}

impl<O: ChildInfoOwner> BrokerRecipient<O> {
    /// Mount the one key this recipient replaced, on its own mailbox and ledger.
    /// It ends with the retention window, the current grant or `current`.
    pub(in crate::session_listener::internal_probe) fn replaced(
        &self,
        intake: &InternalProbeIntake,
        sender_transport: &[u8],
        previous: Replaced,
    ) -> Result<BrokerRecipient<ReplacedOwner<O>>, String> {
        let Replaced {
            grant,
            keys,
            cutover_ms,
            current,
        } = previous;
        if self.cutover_ms.is_some() || !follows(&self.receiver.grant, &grant) || !current() {
            return Err(REFUSED.into());
        }
        let time = self.receiver.time().ok_or(REFUSED)?;
        {
            let (_, recipient) =
                resolve_credentials(&grant, &keys, time).map_err(|_| String::from(REFUSED))?;
            if !keys.recipient.matches_credential(&recipient)
                || !keys.signer.matches_credential(&recipient)
                || keys.recipient.public_key() == self.receiver.keys.recipient.public_key()
            {
                return Err(REFUSED.into());
            }
        }
        BrokerRecipient::open(
            intake,
            grant,
            sender_transport,
            keys,
            ReplacedOwner {
                active: self.receiver.clone(),
                current,
            },
            Some(cutover_ms),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::DirBuilder,
        num::NonZeroU32,
        os::unix::fs::DirBuilderExt as _,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use harw_protocol::e2ee::{
        SEALED_CONTROL_SIGNATURE_BYTES, SealedControlHeader, SealedControlPlane,
        credential::MESSAGE_PUBLIC_KEY_BYTES,
    };
    use harw_session_remote::endpoint_credentials::{
        SealedDeliveryLedger, SealedMessageSigner, SealedRecipientKey,
    };
    use harw_types::ItemId;
    use serde_json::{Value, json};

    use super::super::super::GrantDeadline;
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    const PREVIOUS: u32 = 1;
    const CURRENT: u32 = 2;

    /// Two generations of one enrollment that differ like a key replacement.
    fn enrollment(generation: u32) -> Value {
        let digest = |label: &str| ContentDigest::of(label.as_bytes());
        json!({
            "issuer": "issuer", "issuer_version": 1,
            "deployment": "deployment", "tenant": "tenant", "workspace": "workspace",
            "root": "parent", "context_id": digest(&format!("context-{generation}")),
            "grant_revision": generation, "policy_revision": 1,
            "work_id": "work", "attempt": 1, "owner_epoch": 2,
            "valid_until_ms": u64::MAX,
            "journal": format!("journal-{generation}"),
            "checkpoint_floor": format!("floor-{generation}"),
            "sender": {
                "session": "child", "node": "source",
                "transport_key": digest("source"), "credential": digest("child"),
                "signing_version": 1, "recipient_version": 1, "revision": 1,
                "role": {
                    "kind": "runtime", "instance": "worker", "work_id": "work", "attempt": 1
                }
            },
            "recipient": {
                "session": "parent", "node": "target",
                "transport_key": digest("target"),
                "credential": digest(&format!("parent-{generation}")),
                "signing_version": 1, "recipient_version": generation + 1,
                "revision": generation,
                "role": { "kind": "owner" }
            }
        })
    }

    fn changed(generation: u32, field: &str, value: Value) -> Result<Grant, String> {
        let mut enrollment = enrollment(generation);
        *enrollment.pointer_mut(field).ok_or("fixture field")? = value;
        serde_json::from_value(enrollment).map_err(|error| error.to_string())
    }

    #[test]
    fn only_a_plain_key_replacement_follows_the_previous_grant() -> TestResult {
        let current: Grant = serde_json::from_value(enrollment(CURRENT))?;
        let previous: Grant = serde_json::from_value(enrollment(PREVIOUS))?;
        assert!(follows(&current, &previous));
        assert!(!follows(&previous, &current));
        assert!(!follows(&current, &current));
        let other = ContentDigest::of(b"other");
        for (field, value) in [
            ("/deployment", json!("other")),
            ("/tenant", json!("other")),
            ("/workspace", json!("other")),
            ("/root", json!("other")),
            ("/work_id", json!("other")),
            ("/attempt", json!(2)),
            ("/issuer", json!("other")),
            ("/issuer_version", json!(2)),
            ("/policy_revision", json!(2)),
            ("/owner_epoch", json!(1)),
            ("/journal", json!("journal-1")),
            ("/checkpoint_floor", json!("floor-1")),
            ("/sender/session", json!("other")),
            ("/sender/node", json!("other")),
            ("/sender/transport_key", json!(other)),
            ("/recipient/session", json!("other")),
            ("/recipient/node", json!("other")),
            ("/recipient/transport_key", json!(other)),
            ("/recipient/signing_version", json!(2)),
            ("/recipient/recipient_version", json!(2)),
            ("/recipient/recipient_version", json!(1)),
            ("/recipient/revision", json!(1)),
            (
                "/recipient/credential",
                json!(previous.recipient.credential),
            ),
        ] {
            let current = changed(CURRENT, field, value)?;
            assert!(!follows(&current, &previous), "{field}");
        }
        let newer = changed(PREVIOUS, "/grant_revision", json!(3))?;
        assert!(!follows(&current, &newer));
        Ok(())
    }

    #[test]
    fn a_frame_must_be_sealed_before_the_exact_cutover() -> TestResult {
        let cutover = NonZeroU64::new(1_000).ok_or("cutover")?;
        let sealed_at = |issued_at_ms: u64| {
            let envelope = [7; 8];
            SealedControlFrame::encode(
                &SealedControlHeader {
                    plane: SealedControlPlane::AgentInternal,
                    sender_credential: [1; 32],
                    recipient_credential: [2; 32],
                    context_commitment: [3; 32],
                    message_id: [4; 16],
                    issued_at_ms,
                    expires_at_ms: issued_at_ms + 100,
                    sequence: 0,
                    envelope_len: 8,
                },
                &envelope,
                &[0; SEALED_CONTROL_SIGNATURE_BYTES],
            )
            .map_err(|_| "frame shape")
        };
        assert!(sealed_before(&sealed_at(999)?, cutover));
        assert!(!sealed_before(&sealed_at(1_000)?, cutover));
        assert!(!sealed_before(&sealed_at(1_001)?, cutover));
        assert!(!sealed_before(b"not a sealed frame", cutover));
        Ok(())
    }

    #[test]
    fn retention_ends_with_the_last_eligible_frame_or_the_previous_grant() -> TestResult {
        let cutover = NonZeroU64::new(1_000).ok_or("cutover")?;
        let end = 1_000 + CHILD_INFO_MAX_LIFETIME_MS;
        assert_eq!(retained_until(cutover, NonZeroU64::MAX), end);
        let earlier = NonZeroU64::new(end - 1).ok_or("grant end")?;
        assert_eq!(retained_until(cutover, earlier), end - 1);
        assert_eq!(retained_until(NonZeroU64::MAX, NonZeroU64::MAX), u64::MAX);
        Ok(())
    }

    struct Active {
        live: AtomicBool,
        revisions: Mutex<Vec<u64>>,
    }

    impl Active {
        fn note(&self, grant: &Grant) {
            if let Ok(mut revisions) = self.revisions.lock() {
                revisions.push(grant.grant_revision.get());
            }
        }
    }

    impl ChildInfoOwner for Active {
        fn is_current(&self, grant: &Grant) -> bool {
            self.note(grant);
            self.live.load(Ordering::Acquire)
        }

        fn with_live_attempt<T>(&self, grant: &Grant, effect: impl FnOnce() -> T) -> Option<T> {
            self.note(grant);
            self.live.load(Ordering::Acquire).then(effect)
        }

        fn identify(&self, grant: &Grant, _: &SealedChildInfo<'_>) -> Option<ContentDigest> {
            self.note(grant);
            Some(ContentDigest::of(b"identified"))
        }

        fn enqueue(&self, grant: &Grant, _: &SealedChildInfo<'_>, _: ContentDigest) -> bool {
            self.note(grant);
            true
        }

        fn has_committed<'a>(
            &'a self,
            grant: &'a Grant,
            _: &'a ChildInfoTranscriptReference,
        ) -> Pin<Box<dyn Future<Output = Result<bool, ()>> + Send + 'a>> {
            self.note(grant);
            Box::pin(std::future::ready(Ok(true)))
        }
    }

    #[tokio::test]
    async fn the_current_grant_and_owner_fence_every_use_of_the_previous_key() -> TestResult {
        let root = tempfile::tempdir()?;
        let target = root.path().canonicalize()?.join("target");
        DirBuilder::new().mode(0o700).create(&target)?;
        let mut enrolled = enrollment(CURRENT);
        enrolled["journal"] = json!(target.join("journal"));
        enrolled["checkpoint_floor"] = json!(target.join("floor"));
        let grant: Grant = serde_json::from_value(enrolled)?;
        let scope = grant.context().commitment().map_err(|_| "scope")?;
        let ledger =
            SealedDeliveryLedger::provision(&grant.journal, &grant.checkpoint_floor, scope)?;
        let now = u64::try_from(jiff::Timestamp::now().as_millisecond())?;
        let active = Arc::new(Recipient {
            keys: RecipientKeys {
                issuer: [0; MESSAGE_PUBLIC_KEY_BYTES],
                sender_credential: Vec::new(),
                recipient_credential: Vec::new(),
                recipient: SealedRecipientKey::from_seed(NonZeroU32::MIN, &[1; 32])?,
                signer: SealedMessageSigner::from_seed(NonZeroU32::MIN, &[2; 32])?,
            },
            grant,
            owner: Active {
                live: AtomicBool::new(true),
                revisions: Mutex::new(Vec::new()),
            },
            ledger,
            deadline: GrantDeadline::observe(now + 600_000),
            io: Mutex::new(()),
        });
        let retained = Arc::new(AtomicBool::new(true));
        let owner = ReplacedOwner {
            active: active.clone(),
            current: {
                let retained = retained.clone();
                Box::new(move || retained.load(Ordering::Acquire))
            },
        };
        let previous: Grant = serde_json::from_value(enrollment(PREVIOUS))?;
        let message_id = [1_u8; 16];
        let info = SealedChildInfo::new(message_id, "queued result").map_err(|_| "child info")?;
        let digest = ContentDigest::of(b"identified");
        let evidence: ChildInfoTranscriptReference = serde_json::from_value(json!({
            "frame": digest, "sequence": 0, "message_id": message_id, "retire_at_ms": now,
            "item": ItemId::new(), "result_digest": digest,
        }))?;
        assert!(owner.is_current(&previous));
        assert_eq!(owner.with_live_attempt(&previous, || 7), Some(7));
        assert_eq!(owner.identify(&previous, &info), Some(digest));
        assert!(owner.enqueue(&previous, &info, digest));
        assert_eq!(owner.has_committed(&previous, &evidence).await, Ok(true));

        let refused = |owner: &ReplacedOwner<Active>| {
            let mut ran = false;
            owner.with_live_attempt(&previous, || ran = true).is_none() && !ran
        };
        retained.store(false, Ordering::Release);
        assert!(!owner.is_current(&previous));
        assert!(refused(&owner));

        // The approval ends after the first check, while the lease is held.
        let once = AtomicBool::new(true);
        assert!(refused(&ReplacedOwner {
            active: active.clone(),
            current: Box::new(move || once.swap(false, Ordering::AcqRel)),
        }));

        retained.store(true, Ordering::Release);
        assert!(owner.is_current(&previous));
        active.owner.live.store(false, Ordering::Release);
        assert!(!owner.is_current(&previous));
        assert!(refused(&owner));

        let revisions = active.owner.revisions.lock().map_err(|_| "revisions")?;
        assert!(!revisions.is_empty());
        assert!(
            revisions
                .iter()
                .all(|revision| *revision == u64::from(CURRENT))
        );
        Ok(())
    }
}
