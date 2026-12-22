//! Recipient storage preparation checks the exact public enrollments.
//! No signing seed, KEM secret, owner lease, listener or message is opened.

use harw_session_remote::endpoint_credentials::{
    ChildInfoJournal, EndpointApproval, EndpointApprovalPin, EndpointUse,
};
use serde_json::Value;

use super::*;
use crate::admin::child_info_journal::{Operation, Scope};

const DENIED: &str = "Die versiegelte Empfängerfreigabe ist nicht verfügbar.";

fn verified(
    grant: &Grant,
    issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES],
    sender: &[u8],
    recipient: &[u8],
) -> Result<EndpointApproval, String> {
    let now = u64::try_from(jiff::Timestamp::now().as_millisecond()).map_err(|_| DENIED)?;
    let (source, target) = child_info_recipient::credentials_for(
        grant,
        issuer,
        sender,
        recipient,
        now,
        EndpointUse::SealedControl,
    )?;
    EndpointApproval::from_verified(
        &grant.context(),
        &source,
        &target,
        &grant.journal,
        &grant.checkpoint_floor,
        now,
    )
    .map_err(|_| DENIED.into())
}

pub(super) fn pin_pair(
    path: &Path,
    grant: &Grant,
    keys: &child_info_recipient::DirectKeys,
) -> Result<EndpointApprovalPin, String> {
    let pair = verified(
        grant,
        &keys.issuer,
        &keys.sender_credential,
        &keys.recipient_credential,
    )?;
    ChildInfoJournal::Recipient
        .pin_endpoints(path, &pair)
        .map_err(|_| DENIED.into())
}

/// `path` is the current grant file, because it selects the approval history.
/// Returns the retained time at which the current pair replaced the previous.
#[cfg(feature = "onion-child-info-broker")]
pub(super) fn pin_replaced(
    path: &Path,
    current: (&Grant, &RecipientKeys),
    previous: (&Grant, &RecipientKeys),
) -> Result<(EndpointApprovalPin, std::num::NonZeroU64), String> {
    let pair = |(grant, keys): (&Grant, &RecipientKeys)| {
        verified(
            grant,
            &keys.issuer,
            &keys.sender_credential,
            &keys.recipient_credential,
        )
    };
    ChildInfoJournal::Recipient
        .pin_replaced(path, &pair(current)?, &pair(previous)?)
        .map_err(|_| DENIED.into())
}

pub(crate) fn recipient_journal(path: &Path, operation: &Operation) -> Result<Value, String> {
    let directory = path.parent().ok_or(DENIED)?;
    let owner = directory_identity(directory)?;
    let (config, bytes) = read_pin(path, MAX_CONFIG)?;
    let settings = Settings::parse(&bytes)?;
    let grant = &settings.grant;
    if settings.channels.is_some()
        || settings.receipt_only.is_some() && operation.provisioning()
        || !grant.matches_work()
        || !matches!(
            &grant.sender.role,
            child_info_recipient::Role::Runtime { .. }
        )
        || grant.sender.session == grant.recipient.session
        || grant.sender.transport_key == grant.recipient.transport_key
    {
        return Err(DENIED.into());
    }
    let scope = Scope {
        role: ChildInfoJournal::Recipient,
        context: grant.context().commitment().map_err(|_| DENIED)?,
        journal: &grant.journal,
        floor: &grant.checkpoint_floor,
        config: ContentDigest::of(&bytes),
    };
    let current = || config.current() && directory_identity(directory).ok() == Some(owner);
    if !operation.enrolling() {
        return operation.apply(scope, current);
    }
    let load = |name: &str, limit| read_pin(&directory.join(name), limit);
    let (transport_pin, transport) = load(
        "sender-transport.pub",
        harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN as u64,
    )?;
    let (issuer_pin, public) = load("issuer.pub", MESSAGE_PUBLIC_KEY_BYTES as u64)?;
    let (sender_pin, sender) = load("sender.credential", 8192)?;
    let (recipient_pin, recipient) = load("recipient.credential", 8192)?;
    let public = public.as_slice().try_into().map_err(|_| DENIED)?;
    if harw_node_transport::node_key_fingerprint(&transport)
        != Some(*grant.sender.transport_key.as_bytes())
    {
        return Err(DENIED.into());
    }
    let pair = verified(grant, public, &sender, &recipient)?;
    operation.authorize(path, scope, &pair, || {
        let Ok(now) = u64::try_from(jiff::Timestamp::now().as_millisecond()) else {
            return false;
        };
        current()
            && now < grant.valid_until_ms.get()
            && [&transport_pin, &issuer_pin, &sender_pin, &recipient_pin]
                .into_iter()
                .all(ConfigPin::current)
            && child_info_recipient::credentials_for(
                grant,
                public,
                &sender,
                &recipient,
                now,
                EndpointUse::SealedControl,
            )
            .is_ok()
    })
}
