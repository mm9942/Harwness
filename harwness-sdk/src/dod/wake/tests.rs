//! No network transport or provider access. The fake RPC returns only
//! validated registration metadata and never stores a bearer.

use super::*;
use crate::{BoxFuture, ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, SigningError};
use harw_protocol::channel::DOMAIN_WIRE_MINOR;
use std::{cell::Cell, future::ready};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct OfflineSigner;

impl NodeSigner for OfflineSigner {
    fn sign<'a>(&'a self, _: &'a str, _: &'a [u8]) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async { Err(SigningError) })
    }
}

fn slot(revision: u64) -> WakeReply {
    WakeReply {
        authority: "ab".repeat(32),
        revision,
        expires_unix: None,
    }
}

fn register() -> GuardedWakeRequest {
    GuardedWakeRequest::new(WakeRequest::Register {
        expected_authority: slot(5).authority,
        expected_revision: 5,
        token: "fixture".repeat(8),
    })
}

#[test]
fn ordinary_visits_cannot_negotiate_registration() {
    let offer = options();
    assert!(ClientChannel::Dod.dod_wake_hello(
        DOMAIN_WIRE_MINOR,
        offer.requested_caps,
        &offer.features
    ));
    for ordinary in [
        crate::dod::dod_options(),
        crate::dod::action_options(),
        crate::dod::overview::options(),
    ] {
        assert!(
            !ordinary
                .features
                .iter()
                .any(|name| name == features::DOD_WAKE_V1)
        );
    }
}

#[tokio::test]
async fn pinned_static_profiles_never_dial_and_observations_cannot_cross_visits() -> TestResult {
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1, "label": "fixture", "server_node_id": "test-node",
            "server_public_key_hex": "11".repeat(1952),
            "onion": "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
        })
        .to_string(),
    )?;
    let context = NodeContext::new(
        NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
        std::slice::from_ref(&profile),
    )?;
    let client = context.dod(&profile)?;
    let expected = DodWakeState {
        visit: client.visit.clone(),
        host_epoch: 7,
        reply: slot(2),
    };
    let _ordinary = client.active.lock().await;
    assert!(matches!(client.wake_inspect().await, Err(DodError::Denied)));
    assert!(matches!(
        client.wake_register(&expected, "fixture".repeat(8)).await,
        Err(DodError::Denied)
    ));
    assert!(matches!(
        client.wake_withdraw(&expected).await,
        Err(DodError::Denied)
    ));
    assert!(matches!(
        client.wake_register(&expected, "invalid".into()).await,
        Err(DodError::Invalid)
    ));
    let other = context.dod(&profile)?;
    assert!(matches!(
        other.wake_withdraw(&expected).await,
        Err(DodError::Stale)
    ));
    client.retire();
    assert!(matches!(
        client.wake_inspect().await,
        Err(DodError::Retired)
    ));
    Ok(())
}

#[tokio::test]
async fn bearer_is_sent_once_only_after_exact_same_visit_inspection() -> TestResult {
    let mut calls = 0;
    let expiry = jiff::Timestamp::now().as_second() + 60;
    let reply = exchange(
        register(),
        Some(&slot(5)),
        || Ok(()),
        |request| {
            calls += 1;
            let reply = match (&request, calls) {
                (WakeRequest::Inspect, 1) => slot(5),
                (
                    WakeRequest::Register {
                        expected_revision: 5,
                        ..
                    },
                    2,
                ) => WakeReply {
                    expires_unix: Some(expiry),
                    ..slot(6)
                },
                _ => return ready(Err(DodError::Denied)),
            };
            ready(
                reply
                    .validate_for(&request)
                    .map(|()| reply)
                    .map_err(|_| DodError::Invalid),
            )
        },
    )
    .await?;
    assert_eq!(calls, 2);
    let state = DodWakeState {
        visit: DodSourceIdentity(SessionId::new()),
        host_epoch: 11,
        reply,
    };
    assert_eq!(state.authority(), slot(5).authority);
    assert_eq!(state.revision(), 6);
    assert_eq!(state.expires_unix(), Some(expiry));
    Ok(())
}

#[tokio::test]
async fn concurrent_rotation_or_grant_change_keeps_token_local() {
    for current in [
        slot(6),
        WakeReply {
            expires_unix: Some(jiff::Timestamp::now().as_second() + 600),
            ..slot(5)
        },
        WakeReply {
            authority: "cd".repeat(32),
            ..slot(5)
        },
    ] {
        let mut calls = 0;
        let result = exchange(
            register(),
            Some(&slot(5)),
            || Ok(()),
            |request| {
                calls += 1;
                assert!(matches!(request, WakeRequest::Inspect));
                ready(Ok(current.clone()))
            },
        )
        .await;
        assert!(matches!(result, Err(DodError::Stale)));
        assert_eq!(calls, 1);
    }
}

#[tokio::test]
async fn connection_loss_after_a_write_requires_fresh_inspection() {
    let calls = Cell::new(0);
    let result = exchange(
        register(),
        Some(&slot(5)),
        || {
            if calls.get() == 2 {
                Err(DodError::Retired)
            } else {
                Ok(())
            }
        },
        |request| {
            calls.set(calls.get() + 1);
            ready(if matches!(request, WakeRequest::Inspect) {
                Ok(slot(5))
            } else {
                Err(DodError::Unavailable)
            })
        },
    )
    .await;
    assert!(matches!(result, Err(DodError::WakeOutcomeUnknown)));
    assert_eq!(calls.get(), 2);
}
