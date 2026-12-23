//! Stage the exact sealed frame before opening it and correlate inbox evidence.

use harw_protocol::e2ee::child_info::SealedChildInfo;
use harw_session_remote::endpoint_credentials::{
    ChildInfoDestination as SealedChildInfoAdmission, ChildInfoTranscriptReference,
    EndpointCredentialError, SealedControlOpenError, SealedDeliveryError, SealedDeliveryLedger,
    SealedRecipientKey, authenticate_child_info,
};
use harw_types::{ContentDigest, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SealedChildInfoDeliveryError {
    Invalid,
    NotAdmitted,
    Uncertain,
}

impl std::fmt::Display for SealedChildInfoDeliveryError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Invalid => "invalid sealed child information",
            Self::NotAdmitted => "sealed child information not admitted",
            Self::Uncertain => "sealed child information delivery requires reconciliation",
        })
    }
}

impl std::error::Error for SealedChildInfoDeliveryError {}

#[derive(Clone, Copy)]
pub(super) enum SealedChildInfoIntake {
    New,
    RecoverStaged,
}

/// One encrypted frame and the locally admitted recipient state used to open it.
pub(super) struct SealedChildInfoIngress<'call, 'grant> {
    pub(super) bytes: &'call [u8],
    pub(super) admitted: &'call SealedChildInfoAdmission<'grant>,
    pub(super) key: &'call SealedRecipientKey,
    pub(super) deliveries: &'call SealedDeliveryLedger,
    pub(super) now_ms: u64,
}

/// Admit one frame as informational parent input. Success means the inbox
/// already has the exact operation or accepted it for a future turn.
/// The trusted recipient must bind both callbacks to the same current grant
/// and use the owning controller to check the lease during enqueue.
pub(super) fn receive_sealed_child_info(
    ingress: SealedChildInfoIngress<'_, '_>,
    retain_reference_until_ms: u64,
    intake: SealedChildInfoIntake,
    current_grant: impl Fn() -> bool,
    identify: impl FnOnce(&SessionId, &SessionId, &SealedChildInfo<'_>) -> Option<ContentDigest>,
    enqueue: impl FnOnce(&SessionId, &SessionId, &SealedChildInfo<'_>, ContentDigest) -> bool,
) -> Result<(), SealedChildInfoDeliveryError> {
    use SealedChildInfoDeliveryError::{Invalid, NotAdmitted, Uncertain};

    let SealedChildInfoIngress {
        bytes,
        admitted,
        key,
        deliveries,
        now_ms,
    } = ingress;
    if !current_grant() {
        return Err(NotAdmitted);
    }

    let delivery_error = |error| match error {
        EndpointCredentialError::Invalid => Invalid,
        EndpointCredentialError::NotAdmitted => NotAdmitted,
    };
    let reject_before_enqueue = |error| {
        // The exact reservation was checked. The ledger only records the
        // rejection if there is still no correlation or inbox admission.
        match deliveries.record_child_info_rejection(bytes, now_ms, retain_reference_until_ms) {
            Ok(()) => error,
            Err(_) => Uncertain,
        }
    };
    let frame = authenticate_child_info(bytes, admitted, now_ms).map_err(delivery_error)?;
    let plaintext = frame
        .open_staged_child_info(
            key,
            now_ms,
            &current_grant,
            deliveries,
            matches!(intake, SealedChildInfoIntake::RecoverStaged),
        )
        .map_err(|error| match error {
            SealedControlOpenError::ReservationUnconfirmed(reason) => delivery_error(reason),
            SealedControlOpenError::ReservationUnavailable(error) => match error {
                SealedDeliveryError::NotAdmitted | SealedDeliveryError::Conflict => NotAdmitted,
                _ => Uncertain,
            },
            SealedControlOpenError::RejectedAfterReservation(reason) => {
                reject_before_enqueue(delivery_error(reason))
            }
        })?;
    let info = SealedChildInfo::decode(plaintext.as_bytes())
        .map_err(|_| reject_before_enqueue(Invalid))?;
    let child = admitted.child;
    let parent = admitted.parent;
    if !current_grant() {
        return Err(reject_before_enqueue(NotAdmitted));
    }
    let item = info
        .delivery_id(child, parent)
        .map_err(|_| reject_before_enqueue(Invalid))?;
    let expected =
        identify(child, parent, &info).ok_or_else(|| reject_before_enqueue(NotAdmitted))?;
    deliveries
        .record_child_info_reference(bytes, item, expected, now_ms, retain_reference_until_ms)
        .map_err(|_| Uncertain)?;
    if !current_grant() || !enqueue(child, parent, &info, expected) {
        return Err(Uncertain);
    }
    Ok(())
}

/// Recover the exact correlated information while its original grant and
/// runtime lease still authorize the enqueue. The archive owns idempotency
/// after a consumed item has left the live inbox.
pub(super) fn recover_sealed_child_info(
    ingress: SealedChildInfoIngress<'_, '_>,
    reference: &ChildInfoTranscriptReference,
    current_grant: impl Fn() -> bool,
    enqueue: impl FnOnce(&SessionId, &SessionId, &SealedChildInfo<'_>, ContentDigest) -> bool,
) -> Result<(), SealedChildInfoDeliveryError> {
    use SealedChildInfoDeliveryError::{Invalid, NotAdmitted};

    let SealedChildInfoIngress {
        bytes,
        admitted,
        key,
        deliveries,
        now_ms,
    } = ingress;
    if !current_grant() {
        return Err(NotAdmitted);
    }
    let frame = authenticate_child_info(bytes, admitted, now_ms).map_err(|_| NotAdmitted)?;
    let plaintext = frame
        .open_for_child_info_recovery(key, now_ms, &current_grant, deliveries, reference)
        .map_err(|_| NotAdmitted)?;
    let info = SealedChildInfo::decode(plaintext.as_bytes()).map_err(|_| Invalid)?;
    if info
        .delivery_id(admitted.child, admitted.parent)
        .map_err(|_| Invalid)?
        != reference.item
        || !current_grant()
        || !enqueue(
            admitted.child,
            admitted.parent,
            &info,
            reference.result_digest,
        )
    {
        return Err(NotAdmitted);
    }
    Ok(())
}
