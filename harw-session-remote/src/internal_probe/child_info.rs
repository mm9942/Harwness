//! Grant-bound direct ChildInfo dispatch and receipt-only recovery.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use harw_node_transport::{
    LocalNode, NodeBody, NodeTransportClient, full_body, node_key_fingerprint,
};
use harw_onion::IsolationScope;
use harw_protocol::{
    channel::{
        INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE, INTERNAL_CHILD_INFO_RECEIPT_PATH,
        INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE, INTERNAL_SEALED_CHILD_INFO_PATH,
    },
    e2ee::{
        SealedControlFrame,
        receipt::{SEALED_CHILD_INFO_RECEIPT_BYTES, SealedChildInfoOutcome},
    },
};
use harw_types::ContentDigest;
use http::{HeaderValue, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use tokio::time::Instant;

use super::{
    InternalProbeDialer, InternalProbeError, InternalProbeTarget, authenticate_transport,
    probe_transport,
};
use crate::{
    ConnectCancellation,
    endpoint_credentials::{
        ChildInfoDestination, PostAcknowledgement, SealedChildInfoOutbox, SealedDeliveryError,
        SignedChildInfo, VerifiedTerminalReceipt,
    },
};

mod broker;
pub use broker::{BrokerChildInfoSender, BrokerFetchedChildInfo, ChildInfoBrokerTarget};

/// Direct ChildInfo never retries over a different path or transport.
#[derive(Debug, thiserror::Error)]
pub enum DirectChildInfoSendError {
    #[error("direct ChildInfo stopped before sending: {0}")]
    BeforeSend(InternalProbeError),
    #[error("direct ChildInfo grant unavailable")]
    GrantUnavailable,
    #[error("invalid direct ChildInfo frame")]
    InvalidFrame,
    #[error("direct ChildInfo delivery outcome uncertain")]
    OutcomeUncertain,
    #[error("direct ChildInfo receipt unavailable")]
    ReceiptUnavailable,
    #[error("direct ChildInfo outbox: {0}")]
    Outbox(#[from] SealedDeliveryError),
}

/// Direct sender using a service-purpose transport signer and one enrolled
/// recipient. The current attempt and endpoint credentials come from owner policy.
pub struct DirectChildInfoSender<'a> {
    dialer: &'a InternalProbeDialer<'a>,
    target: &'a InternalProbeTarget,
    local: &'a LocalNode,
    local_key: [u8; 32],
    mailbox: Option<[u8; 32]>,
}

impl<'a> DirectChildInfoSender<'a> {
    pub fn new(
        dialer: &'a InternalProbeDialer<'a>,
        target: &'a InternalProbeTarget,
        local: &'a LocalNode,
    ) -> Result<Self, InternalProbeError> {
        let local_key = node_key_fingerprint(&local.identity.public_key)
            .ok_or(InternalProbeError::Configuration)?;
        if local.node_id() == &target.node || local_key == target.fingerprint {
            return Err(InternalProbeError::Configuration);
        }
        Ok(Self {
            dialer,
            target,
            local,
            local_key,
            mailbox: None,
        })
    }

    /// Submit only the exact pending operation after authenticating the
    /// configured service. A loss after starting the POST is uncertain.
    pub async fn submit_pending(
        &self,
        outbox: &Arc<SealedChildInfoOutbox>,
        destination: &ChildInfoDestination<'_>,
        expected_message_id: [u8; 16],
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), DirectChildInfoSendError> {
        use DirectChildInfoSendError::{
            BeforeSend, GrantUnavailable, InvalidFrame, OutcomeUncertain,
        };
        let deadline = request_deadline(timeout).map_err(BeforeSend)?;
        preflight(deadline, cancellation).map_err(BeforeSend)?;
        if !current_grant() {
            return Err(GrantUnavailable);
        }
        let outbox = outbox.clone();
        let pending = tokio::task::spawn_blocking({
            let outbox = outbox.clone();
            move || outbox.ready_frame()
        })
        .await
        .map_err(|_| SealedDeliveryError::Storage)??;
        let frame = SealedControlFrame::decode(&pending).map_err(|_| InvalidFrame)?;
        if frame.header().message_id != expected_message_id {
            return Err(GrantUnavailable);
        }
        let context = frame.header().context_commitment;
        let observed_at = Instant::now();
        let now = unix_time_ms().ok_or(GrantUnavailable)?;
        let message = SignedChildInfo::from_admitted_ciphertext(pending, destination, now)
            .map_err(|_| GrantUnavailable)?;
        if !self.matches_endpoints(&message) {
            return Err(GrantUnavailable);
        }
        let issued_at = message.issued_at_ms;
        let expires_at = message.expires_at_ms;
        let expiry = observed_at
            .checked_add(Duration::from_millis(expires_at.saturating_sub(now)))
            .ok_or(GrantUnavailable)?;
        let current = || {
            current_grant()
                && Instant::now() < expiry
                && unix_time_ms().is_some_and(|now| (issued_at..expires_at).contains(&now))
        };
        let request = match &self.mailbox {
            Some(mailbox) => {
                broker::request(broker::Operation::Deposit, mailbox, message.ciphertext())?
            }
            None => child_info_request(
                INTERNAL_SEALED_CHILD_INFO_PATH,
                message.ciphertext().clone(),
            )?,
        };
        let mut transport = self
            .connect(
                b"harw.agent-internal.child-info.submit/v1\0",
                &context,
                deadline,
                cancellation,
            )
            .await
            .map_err(BeforeSend)?;
        preflight(deadline, cancellation).map_err(BeforeSend)?;
        if !current() {
            return Err(GrantUnavailable);
        }

        // Every operation past this point must preserve uncertainty unless
        // locally proven unsent or acknowledged by the authenticated inbox.
        let digest = ContentDigest::of(message.ciphertext());
        let submission = tokio::task::spawn_blocking(move || outbox.begin(digest))
            .await
            .map_err(|_| SealedDeliveryError::Uncertain)??;
        let ready = preflight(deadline, cancellation)
            .map_err(BeforeSend)
            .and_then(|()| current().then_some(()).ok_or(GrantUnavailable));
        if let Err(error) = ready {
            tokio::task::spawn_blocking(move || submission.before_send())
                .await
                .map_err(|_| SealedDeliveryError::Uncertain)??;
            return Err(error);
        }

        let send = async {
            let response = transport
                .send_request(request)
                .await
                .map_err(|_| OutcomeUncertain)?;
            let acknowledgement = post_acknowledgement(self.mailbox.is_some(), response.status())
                .ok_or(OutcomeUncertain)?;
            read_exact(response, 0)
                .await
                .map_err(|_| OutcomeUncertain)?;
            Ok::<_, DirectChildInfoSendError>(acknowledgement)
        };
        let acknowledgement = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(OutcomeUncertain),
            result = tokio::time::timeout_at(deadline, send) => result.map_err(|_| OutcomeUncertain)??,
        };
        drop(transport);

        let cancellation = cancellation.clone();
        tokio::task::spawn_blocking(move || {
            submission.acknowledge_if(acknowledgement, || {
                !cancellation.is_cancelled()
                    && Instant::now() < expiry
                    && unix_time_ms().is_some_and(|now| (issued_at..expires_at).contains(&now))
                    && current_grant()
            })
        })
        .await
        .map_err(|_| SealedDeliveryError::Uncertain)??;
        Ok(())
    }

    /// Resolve an uncertain slot using only the dedicated signed receipt
    /// endpoint. A pending response leaves the original ciphertext untouched.
    pub async fn reconcile_pending(
        &self,
        outbox: Arc<SealedChildInfoOutbox>,
        destination: &ChildInfoDestination<'_>,
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<SealedChildInfoOutcome>, DirectChildInfoSendError> {
        use DirectChildInfoSendError::{BeforeSend, GrantUnavailable, InvalidFrame};
        let deadline = request_deadline(timeout).map_err(BeforeSend)?;
        preflight(deadline, cancellation).map_err(BeforeSend)?;
        if !current_grant() {
            return Err(GrantUnavailable);
        }
        let pending = tokio::task::spawn_blocking({
            let outbox = outbox.clone();
            move || outbox.unresolved_frame()
        })
        .await
        .map_err(|_| SealedDeliveryError::Storage)??;
        let frame = SealedControlFrame::decode(&pending).map_err(|_| InvalidFrame)?;
        // Reauthenticate the originally admitted ciphertext. It is never
        // resent for delivery, even after its original delivery window closed.
        let message = SignedChildInfo::from_admitted_ciphertext(
            pending.clone(),
            destination,
            frame.header().issued_at_ms,
        )
        .map_err(|_| GrantUnavailable)?;
        if !self.matches_endpoints(&message) {
            return Err(GrantUnavailable);
        }
        let context = frame.header().context_commitment;
        let mut transport = self
            .connect(
                b"harw.agent-internal.child-info.receipt/v1\0",
                &context,
                deadline,
                cancellation,
            )
            .await
            .map_err(BeforeSend)?;
        preflight(deadline, cancellation).map_err(BeforeSend)?;
        if !current_grant() {
            return Err(GrantUnavailable);
        }

        let (request, pending_status) = match &self.mailbox {
            Some(mailbox) => (
                broker::receipt_query(mailbox, &pending)?,
                StatusCode::NO_CONTENT,
            ),
            None => (
                child_info_request(INTERNAL_CHILD_INFO_RECEIPT_PATH, pending.clone())?,
                StatusCode::ACCEPTED,
            ),
        };
        let Some(wire) = receive_receipt(
            &mut transport,
            request,
            pending_status,
            deadline,
            cancellation,
        )
        .await?
        else {
            return Ok(None);
        };
        drop(transport);
        let observed_at = Instant::now();
        let now = unix_time_ms().ok_or(GrantUnavailable)?;
        let proof = VerifiedTerminalReceipt::new(wire, &pending, destination, now)?;
        let cancellation = cancellation.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            outbox.reconcile_verified_receipt(proof, || {
                if cancellation.is_cancelled() || !current_grant() {
                    return None;
                }
                let elapsed = u64::try_from(observed_at.elapsed().as_millis()).ok()?;
                unix_time_ms().map(|wall| wall.max(now.saturating_add(elapsed)))
            })
        })
        .await
        .map_err(|_| SealedDeliveryError::Uncertain)??;
        Ok(Some(outcome))
    }

    fn matches_endpoints(&self, message: &SignedChildInfo) -> bool {
        let sender_matches = self.local.node_id() == &message.sender_node
            && self.local_key == message.sender_transport_key;
        let recipient_matches = if self.mailbox.is_some() {
            self.target.node != message.recipient_node
                && self.target.fingerprint != message.recipient_transport_key
        } else {
            self.target.node == message.recipient_node
                && self.target.fingerprint == message.recipient_transport_key
        };
        sender_matches && recipient_matches
    }

    async fn connect(
        &self,
        operation: &[u8],
        context: &[u8; 32],
        deadline: Instant,
        cancellation: &ConnectCancellation,
    ) -> Result<NodeTransportClient, InternalProbeError> {
        preflight(deadline, cancellation)?;
        let mut label = Vec::from(operation);
        label.extend_from_slice(context);
        if let Some(mailbox) = self.mailbox {
            label.extend_from_slice(b"broker");
            label.extend_from_slice(&mailbox);
        }
        label.extend_from_slice(&self.local_key);
        label.extend_from_slice(&self.target.fingerprint);
        label.extend_from_slice(&self.target.locator.generation().get().to_be_bytes());
        label.extend_from_slice(self.target.service.as_str().as_bytes());
        let scope =
            IsolationScope::from_label(&label).map_err(|_| InternalProbeError::Configuration)?;
        let establish = async {
            let io = self
                .dialer
                .dial(
                    self.target.locator.locator(),
                    scope,
                    deadline.saturating_duration_since(Instant::now()),
                )
                .await?;
            let mut transport = authenticate_transport(io, self.target, self.local).await?;
            probe_transport(&mut transport, self.target).await?;
            Ok(transport)
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(InternalProbeError::Cancelled),
            result = tokio::time::timeout_at(deadline, establish) => result.map_err(|_| InternalProbeError::Timeout)?,
        }
    }
}

fn child_info_request(
    path: &'static str,
    wire: Bytes,
) -> Result<Request<NodeBody>, DirectChildInfoSendError> {
    Request::post(path)
        .header(header::HOST, "localhost")
        .header(
            header::CONTENT_TYPE,
            INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
        )
        .body(full_body(wire))
        .map_err(|_| DirectChildInfoSendError::InvalidFrame)
}

async fn receive_receipt(
    transport: &mut NodeTransportClient,
    request: Request<NodeBody>,
    pending_status: StatusCode,
    deadline: Instant,
    cancellation: &ConnectCancellation,
) -> Result<Option<Bytes>, DirectChildInfoSendError> {
    use DirectChildInfoSendError::ReceiptUnavailable;
    let receive = async {
        let response = transport
            .send_request(request)
            .await
            .map_err(|_| ReceiptUnavailable)?;
        let expected = match response.status() {
            status if status == pending_status => 0,
            StatusCode::OK
                if response.headers().get(header::CONTENT_TYPE)
                    == Some(&HeaderValue::from_static(
                        INTERNAL_CHILD_INFO_RECEIPT_CONTENT_TYPE,
                    )) =>
            {
                SEALED_CHILD_INFO_RECEIPT_BYTES
            }
            _ => return Err(ReceiptUnavailable),
        };
        let bytes = read_exact(response, expected)
            .await
            .map_err(|_| ReceiptUnavailable)?;
        Ok((expected != 0).then_some(bytes))
    };
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(ReceiptUnavailable),
        result = tokio::time::timeout_at(deadline, receive) => result.map_err(|_| ReceiptUnavailable)?,
    }
}

async fn read_exact(
    response: http::Response<hyper::body::Incoming>,
    expected: usize,
) -> Result<Bytes, ()> {
    if response.headers().contains_key(header::CONTENT_ENCODING) {
        return Err(());
    }
    let body = Limited::new(response.into_body(), expected)
        .collect()
        .await
        .map_err(|_| ())?;
    if body.trailers().is_some() {
        return Err(());
    }
    let bytes = body.to_bytes();
    if bytes.len() != expected {
        return Err(());
    }
    Ok(bytes)
}

fn request_deadline(timeout: Duration) -> Result<Instant, InternalProbeError> {
    if timeout.is_zero() || timeout > Duration::from_secs(120) {
        return Err(InternalProbeError::Configuration);
    }
    Instant::now()
        .checked_add(timeout)
        .ok_or(InternalProbeError::Configuration)
}

fn preflight(
    deadline: Instant,
    cancellation: &ConnectCancellation,
) -> Result<(), InternalProbeError> {
    if cancellation.is_cancelled() {
        return Err(InternalProbeError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(InternalProbeError::Timeout);
    }
    Ok(())
}

fn unix_time_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn post_acknowledgement(brokered: bool, status: StatusCode) -> Option<PostAcknowledgement> {
    match (brokered, status) {
        (true, StatusCode::ACCEPTED) => Some(PostAcknowledgement::BrokerCustody),
        (false, StatusCode::NO_CONTENT) => Some(PostAcknowledgement::InboxAccepted),
        _ => None,
    }
}

#[test]
fn broker_custody_never_confirms_inbox_delivery() {
    assert_eq!(
        post_acknowledgement(true, StatusCode::ACCEPTED),
        Some(PostAcknowledgement::BrokerCustody)
    );
    assert_eq!(
        post_acknowledgement(false, StatusCode::NO_CONTENT),
        Some(PostAcknowledgement::InboxAccepted)
    );
    assert_eq!(post_acknowledgement(true, StatusCode::NO_CONTENT), None);
    assert_eq!(post_acknowledgement(false, StatusCode::ACCEPTED), None);
    assert_eq!(post_acknowledgement(true, StatusCode::OK), None);
}
