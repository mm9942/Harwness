//! Select only the installed independent service and its signed publication.
use super::*;
use crate::onion_identity::sealed::Authority;
use crate::onion_rollover::backup::{INVALID, Inventory, Storage};
use harw_node_transport::AuthHubNodeSigner;

pub(in crate::onion_rollover) fn inventory(
    bytes: &[u8],
    config: &harw_config::ResolvedConfig,
    probe: &[u8],
) -> Result<Inventory> {
    let settings: Config = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let scope = settings.scope;
    let (marker, genesis, nickname) =
        crate::session_listener::managed_backup_probe(probe, &scope).ok_or(INVALID)?;
    let node = NodeId::try_from_str(&scope.node).map_err(|_| INVALID)?;
    if settings.version != VERSION
        || settings.provision
        || settings.reconcile
        || scope.service == CLIENT_ONION_SERVICE
        || scope.plane != RolloverPlane::Internal
        || !(1..=MAX_OFFER_LIFETIME_MS).contains(&settings.offer_lifetime_ms)
        || (settings.operator.is_some()
            && (settings.candidate.is_some() || settings.commit.is_some()))
        || settings.commit.is_some_and(|commit| {
            settings.candidate.is_none()
                || commit.candidate_generation == NonZeroU64::MIN
                || commit.drain_ms > MAX_OFFER_LIFETIME_MS
        })
        || !Authority::resolve(config, AuthHubNodeSigner::service_key_namespace(), &node)
            .map_err(|_| INVALID)?
            .matches_route(&scope.node, scope.transport_fingerprint)
    {
        return Err(INVALID);
    }
    let mut publications = vec![Storage {
        locator: genesis.locator.clone(),
        state: marker.join("state"),
        cache: marker.join("cache"),
        nickname: nickname.into(),
    }];
    publications.extend(
        settings
            .active
            .into_iter()
            .chain(settings.candidate)
            .map(|p| Storage {
                locator: p.locator,
                state: p.state,
                cache: p.cache,
                nickname: p.nickname,
            }),
    );
    let public =
        crate::session_listener::decode_hex(&settings.authority_public_key_hex).ok_or(INVALID)?;
    let service = scope.service.clone();
    Ok(Inventory {
        signer: LocatorSigner::open_scoped(
            &settings.authority_directory,
            scope,
            public,
            RolloverPlane::Internal,
            &service,
        )?,
        genesis,
        checkpoint: settings.retained_checkpoint.ok_or(INVALID)?,
        journal: settings.journal_directory,
        marker,
        exchange: Some(settings.exchange_directory),
        recipients: Vec::new(),
        plan: settings.operator,
        publications,
    })
}
