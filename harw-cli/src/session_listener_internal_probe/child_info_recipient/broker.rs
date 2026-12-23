//! Recipient-side polling for an explicitly pinned opaque ChildInfo broker.

use std::{future::Future, num::NonZeroU64, pin::Pin, sync::Arc, time::Duration};

use bytes::Bytes;
use harw_node_listener::internal_probe::{InternalProbeIntake, SealedChildInfoReceiptOutcome};
use harw_node_transport::{LocalNode, node_key_fingerprint};
use harw_onion::OnionClient;
use harw_session_remote::{
    ConnectCancellation,
    endpoint_credentials::{
        ChildInfoDestination, ChildInfoEvidence, ChildInfoTranscriptReference, SealedDeliveryLedger,
    },
    internal_probe::{
        BrokerChildInfoSender, BrokerFetchedChildInfo, ChildInfoBrokerTarget, InternalProbeDialer,
    },
};
use harw_types::ContentDigest;

use super::{
    ChildInfoOwner, Grant, GrantDeadline, RECEIPT_GRACE_MS, Recipient, RecipientKeys,
    ingress::{SealedChildInfoIngress, SealedChildInfoIntake, recover_sealed_child_info},
    resolve_credentials, validate_grant,
};

#[path = "broker/replaced.rs"]
mod replaced;
pub(in crate::session_listener::internal_probe) use replaced::{Replaced, ReplacedOwner};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVE_INTERVAL: Duration = Duration::from_secs(2);
const IDLE_INTERVAL: Duration = Duration::from_secs(10);
const OWNER_RECHECK: Duration = Duration::from_secs(1);

pub(in crate::session_listener::internal_probe) struct Recovery {
    cancellation: ConnectCancellation,
    _previous: Option<Box<Recovery>>,
}

impl Recovery {
    /// Keep the recipient of the replaced key running no longer than this one.
    pub(in crate::session_listener::internal_probe) fn with_previous(
        mut self,
        previous: Self,
    ) -> Self {
        self._previous = Some(Box::new(previous));
        self
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

pub(in crate::session_listener::internal_probe) struct BrokerRecipient<O> {
    receiver: Arc<Recipient<O>>,
    context: ContentDigest,
    endpoint_deadline: u64,
    /// Set only for a replaced key, which opens nothing sealed from then on.
    cutover_ms: Option<NonZeroU64>,
}

impl<O: ChildInfoOwner> BrokerRecipient<O> {
    pub(in crate::session_listener::internal_probe) fn prepare(
        intake: &InternalProbeIntake,
        grant: Grant,
        sender_transport: &[u8],
        keys: RecipientKeys,
        owner: O,
    ) -> Result<Self, String> {
        Self::open(intake, grant, sender_transport, keys, owner, None)
    }

    fn open(
        intake: &InternalProbeIntake,
        grant: Grant,
        sender_transport: &[u8],
        keys: RecipientKeys,
        owner: O,
        cutover_ms: Option<NonZeroU64>,
    ) -> Result<Self, String> {
        validate_grant(intake, &grant, sender_transport)?;
        let context = grant
            .context()
            .commitment()
            .map_err(|_| "invalid ChildInfo context")?;
        let limit = cutover_ms.map_or(grant.valid_until_ms.get(), |cutover| {
            replaced::retained_until(cutover, grant.valid_until_ms)
        });
        let deadline = GrantDeadline::observe(limit);
        let time = deadline
            .effective_time()
            .filter(|_| deadline.is_live())
            .ok_or("ChildInfo grant expired")?;
        if cutover_ms.is_some_and(|cutover| time < cutover.get()) {
            return Err("ChildInfo clock precedes the recorded key replacement".into());
        }
        let (sender, recipient) = resolve_credentials(&grant, &keys, time)?;
        let endpoint_deadline = grant
            .valid_until_ms
            .get()
            .min(sender.credential().not_after_ms)
            .min(recipient.credential().not_after_ms);
        let ledger = owner
            .with_live_attempt(&grant, || {
                SealedDeliveryLedger::reconcile_child_info_interrupted(
                    &grant.journal,
                    &grant.checkpoint_floor,
                    context,
                    time,
                    endpoint_deadline,
                    RECEIPT_GRACE_MS,
                )
            })
            .ok_or("ChildInfo owner attempt unavailable")?
            .map_err(|error| error.to_string())?;
        let receiver = Arc::new(Recipient {
            grant,
            keys,
            owner,
            ledger,
            deadline,
            io: std::sync::Mutex::new(()),
        });
        Ok(Self {
            receiver,
            context,
            // The ledger keeps the enrollment deadline. Only custody ends earlier.
            endpoint_deadline: endpoint_deadline.min(limit),
            cutover_ms,
        })
    }

    pub(in crate::session_listener::internal_probe) fn start(
        self,
        client: impl Into<Arc<OnionClient>>,
        target: ChildInfoBrokerTarget,
        identity: LocalNode,
    ) -> Result<Recovery, String> {
        let client: Arc<OnionClient> = client.into();
        if identity.node_id() != &self.receiver.grant.recipient.node
            || node_key_fingerprint(&identity.identity.public_key)
                != Some(*self.receiver.grant.recipient.transport_key.as_bytes())
        {
            return Err("ChildInfo broker recovery requires the exact recipient transport".into());
        }
        let dialer = InternalProbeDialer::Onion(&client);
        BrokerChildInfoSender::new(&dialer, &target, &identity)
            .map_err(|_| "invalid ChildInfo broker transport")?;
        let cancellation = ConnectCancellation::new();
        let task_cancellation = cancellation.clone();
        tokio::spawn(async move {
            let dialer = InternalProbeDialer::Onion(&client);
            let Ok(courier) = BrokerChildInfoSender::new(&dialer, &target, &identity) else {
                return;
            };
            let mut delay = Duration::ZERO;
            loop {
                tokio::select! {
                    biased;
                    () = task_cancellation.cancelled() => break,
                    () = tokio::time::sleep(delay.min(self.remaining())) => {}
                }
                if !self.check_owner(&task_cancellation).await {
                    break;
                }
                let operation = task_cancellation.child_token();
                let poll: Pin<Box<dyn Future<Output = bool> + Send + '_>> =
                    Box::pin(self.poll(&courier, &operation));
                let settled = tokio::select! {
                    biased;
                    () = task_cancellation.cancelled() => break,
                    () = self.monitor_owner(&operation) => break,
                    settled = poll => settled,
                };
                delay = if settled {
                    ACTIVE_INTERVAL
                } else {
                    IDLE_INTERVAL
                };
            }
            if self.cutover_ms.is_some() {
                tracing::info!("replaced ChildInfo recipient key released");
            }
        });
        Ok(Recovery {
            cancellation,
            _previous: None,
        })
    }

    /// Time left for this key. An idle task must not hold it any longer.
    fn remaining(&self) -> Duration {
        self.receiver.time().map_or(Duration::ZERO, |time| {
            Duration::from_millis(self.endpoint_deadline.saturating_sub(time))
        })
    }

    fn sealed_in_time(&self, wire: &[u8]) -> bool {
        self.cutover_ms
            .is_none_or(|cutover| replaced::sealed_before(wire, cutover))
    }

    async fn check_owner(&self, cancellation: &ConnectCancellation) -> bool {
        let receiver = self.receiver.clone();
        let cancellation = cancellation.clone();
        let endpoint_deadline = self.endpoint_deadline;
        tokio::task::spawn_blocking(move || {
            !cancellation.is_cancelled()
                && receiver.time().is_some_and(|time| time < endpoint_deadline)
                && receiver.owner.is_current(&receiver.grant)
        })
        .await
        .unwrap_or(false)
    }

    // Keep the durable lease and independently pinned configuration under
    // observation during connection setup, response collection and settlement.
    async fn monitor_owner(&self, cancellation: &ConnectCancellation) {
        while !cancellation.is_cancelled() {
            tokio::time::sleep(OWNER_RECHECK).await;
            if !self.check_owner(cancellation).await {
                cancellation.cancel();
                break;
            }
        }
    }

    async fn poll(
        &self,
        courier: &BrokerChildInfoSender<'_>,
        cancellation: &ConnectCancellation,
    ) -> bool {
        let context = *self.context.as_bytes();
        let network_current = || {
            !cancellation.is_cancelled()
                && self
                    .receiver
                    .time()
                    .is_some_and(|time| time < self.endpoint_deadline)
        };
        let Ok(Some(offer)) = courier
            .fetch(context, REQUEST_TIMEOUT, cancellation, network_current)
            .await
        else {
            return false;
        };
        if !self.check_owner(cancellation).await {
            return false;
        }
        let (wire, deliver) = match offer {
            BrokerFetchedChildInfo::Delivery(wire) => (wire, true),
            BrokerFetchedChildInfo::ReceiptOnly(wire) => (wire, false),
        };
        // A frame sealed after the cutover never reaches the replaced key.
        let deliver = deliver && self.sealed_in_time(&wire);
        let evidence = {
            let receiver = self.receiver.clone();
            let wire = wire.clone();
            let cancellation = cancellation.clone();
            tokio::task::spawn_blocking(move || {
                prepare_offer(&receiver, &wire, deliver, &cancellation)
            })
            .await
        };
        let Ok(Some(evidence)) = evidence else {
            return false;
        };
        if let ChildInfoEvidence::Transcript(reference) = &evidence {
            let receiver = &self.receiver;
            match receiver
                .owner
                .has_committed(&receiver.grant, reference)
                .await
            {
                Ok(true) => {}
                Ok(false) if deliver => {
                    let receiver = self.receiver.clone();
                    let cancellation = cancellation.clone();
                    let reference = reference.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        recover_correlated(&receiver, &wire, &reference, &cancellation);
                    })
                    .await;
                    return false;
                }
                Ok(false) | Err(()) => return false,
            }
        }
        let signed = {
            let receiver = self.receiver.clone();
            let cancellation = cancellation.clone();
            tokio::task::spawn_blocking(move || {
                receiver.sign_fenced(&wire, &evidence, || !cancellation.is_cancelled(), true)
            })
            .await
        };
        let Ok(SealedChildInfoReceiptOutcome::Found(receipt)) = signed else {
            return false;
        };
        if !self.check_owner(cancellation).await {
            return false;
        }
        courier
            .settle(
                context,
                &receipt,
                REQUEST_TIMEOUT,
                cancellation,
                network_current,
            )
            .await
            .is_ok()
            && self.check_owner(cancellation).await
    }
}

fn prepare_offer<O: ChildInfoOwner>(
    receiver: &Recipient<O>,
    wire: &Bytes,
    deliver: bool,
    cancellation: &ConnectCancellation,
) -> Option<ChildInfoEvidence> {
    let _io = receiver.io.lock().ok()?;
    receiver
        .owner
        .with_live_attempt(&receiver.grant, || {
            let admitted = || !cancellation.is_cancelled();
            let time = receiver.time().filter(|_| admitted())?;
            let (sender, recipient) = receiver.resolve_credentials(time).ok()?;
            let endpoint_deadline = receiver
                .grant
                .valid_until_ms
                .get()
                .min(sender.credential().not_after_ms)
                .min(recipient.credential().not_after_ms);
            receiver
                .ledger
                .reconcile_child_info_head(time, endpoint_deadline, RECEIPT_GRACE_MS)
                .ok()?;
            if let Some(evidence) = receiver.ledger.child_info_evidence(wire, time).ok()? {
                return Some(evidence);
            }
            if !deliver {
                return None;
            }
            let mode = match receiver.ledger.staged_child_info(time).ok()? {
                Some(ref staged) if staged.as_slice() == wire.as_ref() => {
                    SealedChildInfoIntake::RecoverStaged
                }
                Some(_) => return None,
                None => SealedChildInfoIntake::New,
            };
            receiver.deliver(wire, mode, &admitted);
            receiver.ledger_evidence(wire, admitted).ok()
        })
        .flatten()
}

fn recover_correlated<O: ChildInfoOwner>(
    receiver: &Recipient<O>,
    wire: &[u8],
    reference: &ChildInfoTranscriptReference,
    cancellation: &ConnectCancellation,
) {
    let Ok(_io) = receiver.io.lock() else {
        return;
    };
    let _ = receiver.owner.with_live_attempt(&receiver.grant, || {
        let Some(time) = receiver.time().filter(|_| !cancellation.is_cancelled()) else {
            return;
        };
        let Ok((sender, recipient)) = receiver.resolve_credentials(time) else {
            return;
        };
        let context = receiver.grant.context();
        let child = &receiver.grant.sender.session;
        let parent = &receiver.grant.recipient.session;
        let destination = ChildInfoDestination {
            child,
            parent,
            sender: &sender,
            recipient: &recipient,
            context: &context,
        };
        let _ = recover_sealed_child_info(
            SealedChildInfoIngress {
                bytes: wire,
                admitted: &destination,
                key: &receiver.keys.recipient,
                deliveries: &receiver.ledger,
                now_ms: time,
            },
            reference,
            || !cancellation.is_cancelled() && receiver.time().is_some(),
            |_, _, info, expected| receiver.owner.enqueue(&receiver.grant, info, expected),
        );
    });
}
