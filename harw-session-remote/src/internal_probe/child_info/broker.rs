//! An explicitly pinned store-and-forward mailbox for one ChildInfo grant.

use harw_protocol::{
    channel::{
        INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE, INTERNAL_CHILD_INFO_BROKER_DEPOSIT,
        INTERNAL_CHILD_INFO_BROKER_FETCH, INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE,
        INTERNAL_CHILD_INFO_BROKER_RECEIPT, INTERNAL_CHILD_INFO_BROKER_SETTLE,
    },
    e2ee::{MAX_SEALED_CONTROL_FRAME_BYTES, SealedControlPlane, receipt::SignedChildInfoReceipt},
};

use super::*;

pub struct ChildInfoBrokerTarget {
    probe: InternalProbeTarget,
    mailbox: [u8; 32],
}

impl ChildInfoBrokerTarget {
    pub fn new(probe: InternalProbeTarget, mailbox: [u8; 32]) -> Result<Self, InternalProbeError> {
        if mailbox == [0; 32] {
            return Err(InternalProbeError::Configuration);
        }
        Ok(Self { probe, mailbox })
    }
}

/// A queued response only confirms custody. The sender advances on an exact
/// signed endpoint receipt, obtained without resending the operation body.
pub struct BrokerChildInfoSender<'a>(DirectChildInfoSender<'a>);

impl<'a> BrokerChildInfoSender<'a> {
    pub fn new(
        dialer: &'a InternalProbeDialer<'a>,
        target: &'a ChildInfoBrokerTarget,
        local: &'a LocalNode,
    ) -> Result<Self, InternalProbeError> {
        let mut transport = DirectChildInfoSender::new(dialer, &target.probe, local)?;
        transport.mailbox = Some(target.mailbox);
        Ok(Self(transport))
    }

    pub async fn submit_pending(
        &self,
        outbox: &Arc<SealedChildInfoOutbox>,
        destination: &ChildInfoDestination<'_>,
        expected_message_id: [u8; 16],
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), DirectChildInfoSendError> {
        self.0
            .submit_pending(
                outbox,
                destination,
                expected_message_id,
                timeout,
                cancellation,
                current_grant,
            )
            .await
    }

    pub async fn reconcile_pending(
        &self,
        outbox: Arc<SealedChildInfoOutbox>,
        destination: &ChildInfoDestination<'_>,
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<SealedChildInfoOutcome>, DirectChildInfoSendError> {
        self.0
            .reconcile_pending(outbox, destination, timeout, cancellation, current_grant)
            .await
    }

    /// Take one bounded ciphertext offer. A proof-source offer is for receipt
    /// reconstruction only and must never enter the delivery path.
    pub async fn fetch(
        &self,
        context: [u8; 32],
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Sync,
    ) -> Result<Option<BrokerFetchedChildInfo>, DirectChildInfoSendError> {
        let Some((wire, receipt_only)) = self
            .exchange(
                Operation::Fetch,
                &[],
                context,
                timeout,
                cancellation,
                current_grant,
            )
            .await?
        else {
            return Ok(None);
        };
        let frame = SealedControlFrame::decode(&wire)
            .map_err(|_| DirectChildInfoSendError::InvalidFrame)?;
        if frame.header().context_commitment != context
            || frame.header().plane != SealedControlPlane::AgentInternal
        {
            return Err(DirectChildInfoSendError::InvalidFrame);
        }
        Ok(Some(if receipt_only {
            BrokerFetchedChildInfo::ReceiptOnly(wire)
        } else {
            BrokerFetchedChildInfo::Delivery(wire)
        }))
    }

    /// Forward a final receipt signed by the exact granted recipient.
    pub async fn settle(
        &self,
        context: [u8; 32],
        receipt: &[u8],
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Sync,
    ) -> Result<(), DirectChildInfoSendError> {
        SignedChildInfoReceipt::decode(receipt)
            .map_err(|_| DirectChildInfoSendError::InvalidFrame)?;
        self.exchange(
            Operation::Settle,
            receipt,
            context,
            timeout,
            cancellation,
            current_grant,
        )
        .await
        .map(|_| ())
    }

    async fn exchange(
        &self,
        operation: Operation,
        argument: &[u8],
        context: [u8; 32],
        timeout: Duration,
        cancellation: &ConnectCancellation,
        current_grant: impl Fn() -> bool + Sync,
    ) -> Result<Option<(Bytes, bool)>, DirectChildInfoSendError> {
        use DirectChildInfoSendError::{BeforeSend, GrantUnavailable, OutcomeUncertain};
        let deadline = request_deadline(timeout).map_err(BeforeSend)?;
        preflight(deadline, cancellation).map_err(BeforeSend)?;
        let mailbox = self.0.mailbox.ok_or(GrantUnavailable)?;
        if !current_grant() || context == [0; 32] {
            return Err(GrantUnavailable);
        }
        let request = request(operation, &mailbox, argument)?;
        let mut connection = self
            .0
            .connect(
                operation.path().as_bytes(),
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
        let send = async {
            let response = connection
                .send_request(request)
                .await
                .map_err(|_| OutcomeUncertain)?;
            let result = match (operation, response.status()) {
                (Operation::Fetch | Operation::Settle, StatusCode::NO_CONTENT) => {
                    read_exact(response, 0)
                        .await
                        .map_err(|_| OutcomeUncertain)?;
                    None
                }
                (Operation::Fetch, StatusCode::OK) => {
                    if response.headers().contains_key(header::CONTENT_ENCODING) {
                        return Err(OutcomeUncertain);
                    }
                    let mime = response.headers().get(header::CONTENT_TYPE);
                    let receipt_only = mime
                        == Some(&HeaderValue::from_static(
                            INTERNAL_CHILD_INFO_BROKER_PROOF_SOURCE_CONTENT_TYPE,
                        ));
                    if !receipt_only
                        && mime
                            != Some(&HeaderValue::from_static(
                                INTERNAL_SEALED_CHILD_INFO_CONTENT_TYPE,
                            ))
                    {
                        return Err(OutcomeUncertain);
                    }
                    let body = Limited::new(response.into_body(), MAX_SEALED_CONTROL_FRAME_BYTES)
                        .collect()
                        .await
                        .map_err(|_| OutcomeUncertain)?;
                    if body.trailers().is_some() {
                        return Err(OutcomeUncertain);
                    }
                    Some((body.to_bytes(), receipt_only))
                }
                _ => return Err(OutcomeUncertain),
            };
            if !current_grant() {
                return Err(GrantUnavailable);
            }
            Ok(result)
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(OutcomeUncertain),
            result = tokio::time::timeout_at(deadline, send) => result.map_err(|_| OutcomeUncertain)?,
        }
    }
}

pub enum BrokerFetchedChildInfo {
    Delivery(Bytes),
    ReceiptOnly(Bytes),
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Deposit,
    Fetch,
    Settle,
    Receipt,
}

impl Operation {
    fn path(&self) -> &'static str {
        match self {
            Self::Deposit => INTERNAL_CHILD_INFO_BROKER_DEPOSIT,
            Self::Fetch => INTERNAL_CHILD_INFO_BROKER_FETCH,
            Self::Settle => INTERNAL_CHILD_INFO_BROKER_SETTLE,
            Self::Receipt => INTERNAL_CHILD_INFO_BROKER_RECEIPT,
        }
    }
}

pub(super) fn receipt_query(
    mailbox: &[u8; 32],
    ciphertext: &[u8],
) -> Result<Request<NodeBody>, DirectChildInfoSendError> {
    let digest = ContentDigest::of(ciphertext);
    request(Operation::Receipt, mailbox, digest.as_bytes())
}

pub(super) fn request(
    operation: Operation,
    mailbox: &[u8; 32],
    argument: &[u8],
) -> Result<Request<NodeBody>, DirectChildInfoSendError> {
    let mut wire = Vec::with_capacity(mailbox.len() + argument.len());
    wire.extend_from_slice(mailbox);
    wire.extend_from_slice(argument);
    Request::post(operation.path())
        .header(header::HOST, "localhost")
        .header(
            header::CONTENT_TYPE,
            INTERNAL_CHILD_INFO_BROKER_CONTENT_TYPE,
        )
        .body(full_body(wire))
        .map_err(|_| DirectChildInfoSendError::InvalidFrame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn receipt_queries_send_only_the_mailbox_and_ciphertext_digest()
    -> Result<(), Box<dyn std::error::Error>> {
        let mailbox = [9; 32];
        let ciphertext = b"the exact retained ciphertext";
        let request = receipt_query(&mailbox, ciphertext)?;
        assert_eq!(request.uri().path(), INTERNAL_CHILD_INFO_BROKER_RECEIPT);
        let wire = request
            .into_body()
            .collect()
            .await
            .map_err(std::io::Error::other)?
            .to_bytes();
        assert_eq!(wire.len(), 64);
        assert_eq!(&wire[..32], &mailbox);
        assert_eq!(&wire[32..], ContentDigest::of(ciphertext).as_bytes());
        Ok(())
    }
}
