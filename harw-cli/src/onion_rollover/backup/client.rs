//! Read the publisher's typed inventory without opening the operator for write.
use super::*;
use crate::onion_rollover::backup::{INVALID, Inventory, Storage};

pub(in crate::onion_rollover) fn inventory(
    bytes: &[u8],
    config: &harw_config::ResolvedConfig,
    remote: &Path,
) -> Result<Inventory> {
    let settings: Config = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let scope = &settings.scope;
    let recipient =
        crate::session_listener::decode_hex(&settings.recipient_public_key_hex).ok_or(INVALID)?;
    if settings.version != VERSION
        || settings.provision
        || settings.reconcile
        || !(1..=32).contains(&settings.publications.len())
        || (settings.operator.is_some() && settings.proposal.is_some())
        || scope.service != CLIENT_ONION_SERVICE
        || scope.plane != RolloverPlane::Client
        || node_key_fingerprint(&recipient) != Some(scope.recipient_fingerprint)
        || !crate::admin::client_authority(config)
            .map_err(|_| INVALID)?
            .matches_route(&scope.node, scope.transport_fingerprint)
    {
        return Err(INVALID);
    }
    crate::onion_rollover::recipients::Controller::decode(bytes)?;
    let public =
        crate::session_listener::decode_hex(&settings.authority_public_key_hex).ok_or(INVALID)?;
    Ok(Inventory {
        signer: LocatorSigner::open(&settings.authority_directory, settings.scope, public)?,
        genesis: settings.genesis,
        checkpoint: settings.retained_checkpoint.ok_or(INVALID)?,
        journal: settings.journal_directory,
        marker: remote.to_owned(),
        exchange: settings.recovery_directory,
        recipients: settings.recipients,
        plan: settings.operator,
        publications: settings
            .publications
            .into_iter()
            .map(|p| Storage {
                locator: p.locator,
                state: p.state,
                cache: p.cache,
                nickname: p.nickname,
            })
            .collect(),
    })
}
