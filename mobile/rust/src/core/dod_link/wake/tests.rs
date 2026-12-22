//! Local RPC fixtures only. No Onion bootstrap or push delivery.

use super::*;
use harw_protocol::channel::DOMAIN_WIRE_MINOR;
use std::{cell::Cell, future::ready};

fn slot(revision: u64) -> WakeReply {
    WakeReply {
        authority: "ab".repeat(32),
        revision,
        expires_unix: None,
    }
}

fn registration() -> GuardedWakeRequest {
    GuardedWakeRequest::new(WakeRequest::Register {
        expected_authority: slot(3).authority,
        expected_revision: 3,
        token: "fixture".repeat(8),
    })
}

#[test]
fn only_the_current_exclusive_wake_hello_is_admitted() {
    let offer = options();
    assert!(ClientChannel::Dod.dod_wake_hello(
        DOMAIN_WIRE_MINOR,
        offer.requested_caps,
        &offer.features
    ));
    assert!(!crate::core::dod_link::DOD_FEATURES.contains(&features::DOD_WAKE_V1));
    let mut hello = HelloAck {
        wire_minor: DOMAIN_WIRE_MINOR,
        host_epoch: 17,
        granted: ClientCaps::OBSERVE,
        features: offer.features,
    };
    assert!(admitted(&hello, 17));
    assert!(!admitted(&hello, 18));
    hello.features.push(features::DOD_READ_V1.into());
    assert!(!admitted(&hello, 17));
    hello.features.remove(0);
    assert!(!admitted(&hello, 17));
    hello.features = options().features;
    hello.host_epoch = 0;
    assert!(!admitted(&hello, 0));
}

#[test]
fn ffi_rejects_malformed_writes_and_never_uses_an_absent_session() -> Result<(), MobileError> {
    let core = MobileCore::new(vec![13; 32], "fixture".into())?;
    assert!(matches!(
        core.dod_wake_inspect(1),
        Err(MobileError::Disconnected)
    ));
    assert!(matches!(
        core.dod_wake_register(1, 0, slot(0).authority, "fixture".repeat(8)),
        Err(MobileError::Disconnected)
    ));
    assert!(matches!(
        core.dod_wake_withdraw(1, 2, slot(0).authority),
        Err(MobileError::Disconnected)
    ));
    assert!(matches!(
        core.dod_wake_register(1, 0, slot(0).authority, "bad/path".repeat(8)),
        Err(MobileError::Denied { .. })
    ));
    assert!(matches!(
        core.dod_wake_withdraw(1, u64::MAX, slot(0).authority),
        Err(MobileError::Denied { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn recheck_never_rebases_the_approved_authority_or_revision() {
    for changed in [
        slot(4),
        WakeReply {
            authority: "ba".repeat(32),
            ..slot(3)
        },
        WakeReply {
            expires_unix: Some(1),
            ..slot(3)
        },
    ] {
        let calls = Cell::new(0);
        let result = exchange(
            registration(),
            || Ok(()),
            |request| {
                assert!(matches!(request, WakeRequest::Inspect));
                calls.set(calls.get() + 1);
                ready(Ok(changed.clone()))
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.get(), 1);
    }
}

#[tokio::test]
async fn link_retirement_suppresses_dispatch_and_late_replies() {
    for retire_at in [0, 1, 2] {
        let calls = Cell::new(0);
        let result = exchange(
            registration(),
            || {
                if calls.get() == retire_at {
                    Err(MobileError::Disconnected)
                } else {
                    Ok(())
                }
            },
            |request| {
                calls.set(calls.get() + 1);
                let reply = if matches!(request, WakeRequest::Inspect) {
                    slot(3)
                } else {
                    WakeReply {
                        expires_unix: Some(jiff::Timestamp::now().as_second() + 60),
                        ..slot(4)
                    }
                };
                ready(Ok(reply))
            },
        )
        .await;
        assert!(matches!(result, Err(MobileError::Disconnected)));
        assert_eq!(calls.get(), retire_at);
    }
}

#[tokio::test]
async fn token_rotation_cannot_extend_the_approved_expiry() {
    let expires = jiff::Timestamp::now().as_second() + 600;
    for changed in [false, true] {
        let result = exchange(
            registration(),
            || Ok(()),
            |request| {
                let inspecting = matches!(request, WakeRequest::Inspect);
                let end = if !inspecting && changed {
                    expires + 60
                } else {
                    expires
                };
                ready(Ok(WakeReply {
                    expires_unix: Some(end),
                    ..slot(if inspecting { 3 } else { 4 })
                }))
            },
        )
        .await;
        if changed {
            assert!(matches!(result, Err(MobileError::Ambiguous { .. })));
        } else {
            assert!(matches!(result, Ok(reply) if reply.expires_unix == Some(expires)));
        }
    }
}

#[tokio::test]
async fn unconfirmed_writes_are_never_replayed_or_echoed() {
    let calls = Cell::new(0);
    let result = exchange(
        registration(),
        || Ok(()),
        |request| {
            calls.set(calls.get() + 1);
            ready(match request {
                WakeRequest::Inspect | WakeRequest::InspectStanding => Ok(slot(3)),
                WakeRequest::Register { token, .. }
                | WakeRequest::RegisterStanding { token, .. } => Err(PortError::Transport(token)),
                WakeRequest::Withdraw { .. } => unreachable!(),
            })
        },
    )
    .await;
    assert_eq!(calls.get(), 2);
    assert!(
        matches!(result, Err(MobileError::Ambiguous { detail }) if !detail.contains("fixture"))
    );
}

#[tokio::test]
async fn inspection_and_withdrawal_project_only_opaque_state() -> Result<(), MobileError> {
    let inspected = exchange(
        GuardedWakeRequest::new(WakeRequest::Inspect),
        || Ok(()),
        |request| {
            assert!(matches!(request, WakeRequest::Inspect));
            ready(Ok(slot(3)))
        },
    )
    .await?;
    let mut calls = 0;
    let withdrawn = exchange(
        GuardedWakeRequest::new(WakeRequest::Withdraw {
            expected_authority: inspected.authority,
            expected_revision: inspected.revision,
        }),
        || Ok(()),
        |request| {
            calls += 1;
            ready(match request {
                WakeRequest::Inspect => Ok(slot(3)),
                WakeRequest::Withdraw {
                    expected_revision: 3,
                    ..
                } => Ok(slot(4)),
                _ => unreachable!(),
            })
        },
    )
    .await?;
    let projection = MobileDodWakeState::from(withdrawn);
    assert_eq!(calls, 2);
    assert_eq!(projection.authority, slot(4).authority);
    assert_eq!(projection.revision, 4);
    assert_eq!(projection.expires_unix, None);
    Ok(())
}

#[tokio::test]
async fn an_older_node_is_asked_once_more_without_standing_consents() -> Result<(), MobileError> {
    let mut kinds = Vec::new();
    let state = inspect(
        || Ok(()),
        |request| {
            let known = matches!(request, WakeRequest::Inspect);
            kinds.push(known);
            ready(if known {
                Ok(slot(3))
            } else {
                Err(PortError::Protocol("unknown kind".into()))
            })
        },
    )
    .await?;
    assert_eq!(kinds, [false, true]);
    assert!(!state.standing);
    let state = inspect(|| Ok(()), |_| ready(Ok(slot(3)))).await?;
    assert!(state.standing);
    Ok(())
}

#[tokio::test]
async fn a_refusal_is_never_repeated_as_a_plain_inspection() {
    let calls = Cell::new(0);
    let result = inspect(
        || Ok(()),
        |_| {
            calls.set(calls.get() + 1);
            ready(Err(PortError::Denied("fixture".into())))
        },
    )
    .await;
    assert_eq!(calls.get(), 1);
    assert!(matches!(result, Err(MobileError::Denied { .. })));
}
