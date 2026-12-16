use std::fs;
use std::path::Path;

use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use serde_json::Value;

use super::ServerIdentity;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CURRENT: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
const CANDIDATE: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";

fn server(dir: &Path) -> ServerIdentity {
    ServerIdentity {
        node_id: "host".into(),
        public_key_hex: "01".repeat(ML_DSA_65_PUBLIC_KEY_LEN),
        endpoint: "192.0.2.1:443".into(),
        onion_locator_file: Some(dir.join("onion/locator")),
        rollover_config: None,
        admin_url: Some("https://admin.example.org".into()),
    }
}

fn profile(server: &ServerIdentity, remote: &Path) -> TestResult<Value> {
    let link = server.deep_link("request", remote, "tenant")?;
    let encoded = link
        .strip_prefix("harw://profile?req=request&data=")
        .ok_or("link")?;
    let bytes = data_encoding::BASE64URL_NOPAD.decode(encoded.as_bytes())?;
    let profile: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(profile["server_node_id"], server.node_id);
    assert_eq!(profile["server_public_key_hex"], server.public_key_hex);
    assert_eq!(profile["endpoint"], server.endpoint);
    Ok(profile)
}

#[test]
fn static_enrollment_requires_a_consistent_locator_and_direct_only_ignores_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let remote = dir.path().canonicalize()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&remote, fs::Permissions::from_mode(0o700))?;
    }
    let mut identity = server(&remote);
    fs::create_dir(remote.join("onion"))?;
    let locator = remote.join("onion/locator");
    assert!(profile(&identity, &remote).is_err());
    fs::write(&locator, "bogus.onion:443")?;
    assert!(profile(&identity, &remote).is_err());
    fs::write(&locator, format!("{CURRENT}\n"))?;
    assert_eq!(profile(&identity, &remote)?["onion"], CURRENT);
    fs::create_dir(remote.join("onion.identity-backup"))?;
    fs::write(remote.join("onion.identity-backup/locator"), CURRENT)?;
    assert_eq!(profile(&server(&remote), &remote)?["onion"], CURRENT);
    fs::write(&locator, CANDIDATE)?;
    assert!(profile(&identity, &remote).is_err());
    identity.onion_locator_file = None;
    assert!(profile(&identity, &remote)?.get("onion").is_none());
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
mod managed {
    use std::os::unix::fs::PermissionsExt as _;

    use aws_lc_rs::signature::{KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
    use harw_node_transport::node_key_fingerprint;
    use harw_protocol::channel::CLIENT_ONION_SERVICE;
    use harw_protocol::onion_rollover::{
        DecisionKind, ML_DSA_87_SIGNATURE_BYTES, RolloverPlane, RouteDecision, RouteOffer,
        RouteScope, RouteVersion, SignedDecision, SignedOffer, VERSION, digest,
    };
    use serde_json::json;

    use super::*;
    use crate::onion_identity::publication_fence::ClientPublicationFence;
    use crate::session_listener::PEERS_FILE;

    fn sign(key: &PqdsaKeyPair, message: &[u8]) -> TestResult<Vec<u8>> {
        let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
        assert_eq!(key.sign(message, &mut signature)?, signature.len());
        Ok(signature)
    }

    fn write_json(path: &Path, value: &Value) -> TestResult {
        harw_fsutil::write_atomic(
            path,
            &serde_json::to_vec(value)?,
            harw_fsutil::AtomicWriteOptions::private(),
        )?;
        Ok(())
    }

    fn committed(
        key: &PqdsaKeyPair,
        offer: &SignedOffer,
        anchor: [u8; 32],
    ) -> TestResult<([u8; 32], Value)> {
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.offer.commitment()?,
            rotation_id: offer.offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 150,
            decision_epoch: 1,
            kind: DecisionKind::Commit {
                drain_until_ms: 175,
            },
        };
        let record = decision.commitment()?;
        let decision = SignedDecision {
            signature: sign(key, &decision.transcript()?)?,
            decision,
        };
        let after = json!({
            "version": VERSION, "anchor": anchor, "pending": null, "staged": null,
            "history": [{"offer": offer, "decision": decision, "stage": {
                "publication": 1, "challenge": vec![1; 32], "observed_at_ms": 125,
                "checkpoint": offer.offer.staged_checkpoint(anchor)?,
            }}],
        });
        Ok((record, after))
    }

    #[test]
    fn managed_enrollment_follows_only_retained_signed_commits_across_restart() -> TestResult {
        let dir = tempfile::tempdir()?;
        let remote = dir.path().canonicalize()?;
        fs::set_permissions(&remote, fs::Permissions::from_mode(0o700))?;
        let mut identity = server(&remote);
        let config = remote.join("rollover.json");
        identity.rollover_config = Some(config.clone());
        fs::create_dir(remote.join("onion"))?;
        let locator = remote.join("onion/locator");
        fs::write(&locator, CANDIDATE)?;
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref();
        let recipient = "02".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
        fs::write(remote.join(PEERS_FILE), format!("peer|{recipient}\n"))?;
        let scope = RouteScope {
            deployment: "test".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: identity.node_id.clone(),
            transport_fingerprint: node_key_fingerprint(&[1; ML_DSA_65_PUBLIC_KEY_LEN])
                .ok_or("host")?,
            tenant: "tenant".into(),
            recipient_node: "peer".into(),
            recipient_fingerprint: node_key_fingerprint(&[2; ML_DSA_65_PUBLIC_KEY_LEN])
                .ok_or("peer")?,
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "authority".into(),
            authority_version: 1,
        };
        let genesis = RouteVersion {
            generation: 1,
            locator: CURRENT.into(),
        };
        let anchor = genesis.anchor(&scope, digest(public))?;
        write_json(
            &config,
            &json!({
                "version": VERSION,
                "scope": scope,
                "recipient_public_key_hex": recipient,
                "authority_public_key_hex": data_encoding::HEXLOWER.encode(public),
                "authority_directory": remote.join("not-readable-by-admin"),
                "journal_directory": remote,
                "genesis": genesis,
                "provision": true,
                "publications": [
                    {"locator": CURRENT, "state": remote.join("a"), "cache": remote.join("b"), "nickname": "old"},
                    {"locator": CANDIDATE, "state": remote.join("c"), "cache": remote.join("d"), "nickname": "new"}
                ],
            }),
        )?;
        let offer = RouteOffer {
            version: VERSION,
            scope,
            prior: genesis,
            prior_record: anchor,
            prior_lineage: anchor,
            prior_high_water: 1,
            candidate: RouteVersion {
                generation: 2,
                locator: CANDIDATE.into(),
            },
            rotation_id: [3; 16],
            probe_nonce: [4; 32],
            not_before_ms: 100,
            expires_at_ms: 200,
        };
        let offer = SignedOffer {
            signature: sign(&key, &offer.transcript()?)?,
            offer,
        };
        let state = remote.join("controller-v1.json");
        let before = json!({
            "version": VERSION, "anchor": anchor, "history": [], "pending": offer, "staged": null,
        });
        write_json(&state, &before)?;
        assert!(profile(&identity, &remote).is_err());
        let fence = ClientPublicationFence::managed(&remote, anchor)?;
        assert_eq!(profile(&identity, &remote)?["onion"], CURRENT);
        assert!(profile(&server(&remote), &remote).is_err());
        fs::write(&locator, CURRENT)?;
        let (record, after) = committed(&key, &offer, anchor)?;
        write_json(&state, &after)?;
        assert!(profile(&identity, &remote).is_err());
        fence.retain_active(record, |previous| previous == anchor)?;
        assert_eq!(profile(&identity, &remote)?["onion"], CANDIDATE);
        drop(fence);
        let _reopened = ClientPublicationFence::managed(&remote, anchor)?;
        let restarted = ServerIdentity {
            rollover_config: Some(config),
            ..server(&remote)
        };
        assert_eq!(profile(&restarted, &remote)?["onion"], CANDIDATE);
        fs::remove_file(&locator)?;
        assert_eq!(profile(&restarted, &remote)?["onion"], CANDIDATE);
        let wal = remote.join("controller-v1.pending");
        write_json(&wal, &json!({}))?;
        assert!(profile(&restarted, &remote).is_err());
        fs::remove_file(wal)?;
        write_json(&state, &before)?;
        assert!(profile(&restarted, &remote).is_err());
        let mut damaged = after.clone();
        damaged["history"][0]["decision"]["signature"] = json!(vec![0; ML_DSA_87_SIGNATURE_BYTES]);
        write_json(&state, &damaged)?;
        assert!(profile(&restarted, &remote).is_err());
        write_json(&state, &after)?;
        assert!(
            restarted
                .deep_link("request", &remote, "other-tenant")
                .is_err()
        );
        let mut wrong_host = restarted.clone();
        wrong_host.public_key_hex = "03".repeat(ML_DSA_65_PUBLIC_KEY_LEN);
        assert!(profile(&wrong_host, &remote).is_err());
        fs::write(
            remote.join(PEERS_FILE),
            format!("peer|{recipient}\npeer|{recipient}\n"),
        )?;
        assert!(profile(&restarted, &remote).is_err());
        fs::remove_file(remote.join(PEERS_FILE))?;
        assert!(profile(&restarted, &remote).is_err());
        Ok(())
    }
}
