use super::*;

const ACTORS: Identities = Identities {
    escalator: 982,
    sentinel: 981,
    gateway: 1001,
    approver: 1002,
};
const APPROVER: Peer = Peer {
    uid: 1002,
    pid: 42,
    start_ticks: 5521,
};
const DIGEST: [u8; 32] = [1; 32];
const POLICY: [u8; 32] = [2; 32];

fn pending() -> PendingApproval {
    PendingApproval {
        peer: APPROVER,
        proposal_digest: DIGEST,
        record_digest: DIGEST,
        policy_digest: POLICY,
        kernel_id: 184,
        expires_at: 20,
    }
}

fn current() -> CurrentApproval {
    CurrentApproval {
        peer: APPROVER,
        proposal_digest: DIGEST,
        record_digest: DIGEST,
        policy_digest: POLICY,
        kernel_id: 184,
        now: 19,
        connected: true,
    }
}

#[test]
fn independent_uids_exclude_root_gateway_sentinel_and_wrong_service() {
    assert!(ACTORS.admits(982, APPROVER.uid));
    assert!(!ACTORS.admits(981, APPROVER.uid));
    for uid in [0, 981, 982, 1001, 2000] {
        assert!(!ACTORS.admits(982, uid));
    }
    let alias = Identities {
        approver: 1001,
        ..ACTORS
    };
    assert!(!alias.valid());
    let root = Identities {
        sentinel: 0,
        ..ACTORS
    };
    assert!(!root.valid());
}

#[test]
fn only_live_exact_approved_subject_and_target_can_commit() {
    let before = current();
    let authorized = pending().confirm(before, true, false);
    assert!(authorized.is_some());
    assert!(pending().confirm(before, false, true).is_none());
    for stale in [
        CurrentApproval {
            peer: Peer {
                start_ticks: 9999,
                ..APPROVER
            },
            ..before
        },
        CurrentApproval {
            peer: Peer {
                uid: 1001,
                ..APPROVER
            },
            ..before
        },
        CurrentApproval {
            proposal_digest: [9; 32],
            ..before
        },
        CurrentApproval {
            record_digest: [9; 32],
            ..before
        },
        CurrentApproval {
            policy_digest: [9; 32],
            ..before
        },
        CurrentApproval {
            kernel_id: 185,
            ..before
        },
        CurrentApproval { now: 20, ..before },
        CurrentApproval {
            connected: false,
            ..before
        },
    ] {
        assert!(
            pending().confirm(stale, true, true).is_none()
                && authorized.as_ref().is_some_and(|grant| !grant.check(stale)),
            "changed approval input: {stale:?}"
        );
    }
}

#[test]
fn irreversible_acknowledgement_is_carried_only_when_the_human_gave_it() {
    for given in [false, true] {
        let grant = pending().confirm(current(), true, given);
        assert!(grant.is_some_and(|grant| grant.irreversible_ack() == given));
    }
}

#[test]
fn process_readback_needs_one_exact_kernel_state() {
    assert_eq!(parse_populated("populated 1\nfrozen 1\n"), Some(true));
    assert_eq!(parse_populated("populated 0\nfrozen 0\n"), Some(false));
    for malformed in [
        "",
        "frozen 0\n",
        "populated 0\npopulated 1\n",
        "populated 00\n",
        "populated 0",
        "populated 0 \n",
    ] {
        assert_eq!(parse_populated(malformed), None, "{malformed:?}");
    }
}

#[test]
fn freeze_readback_needs_one_exact_kernel_state() {
    assert_eq!(parse_frozen("populated 1\nfrozen 1\n"), Some(true));
    assert_eq!(parse_frozen("populated 1\nfrozen 0\n"), Some(false));
    for malformed in [
        "populated 1\n",
        "frozen 1\nfrozen 0\n",
        "frozen 01\n",
        "frozen 1",
        "frozen 1 \n",
    ] {
        assert_eq!(parse_frozen(malformed), None, "{malformed:?}");
    }
}

#[test]
fn proof_expires_no_later_than_displayed_human_deadline() {
    assert_eq!(proof_expiry(100, 190), Some(115));
    assert_eq!(proof_expiry(185, 190), Some(190));
    assert_eq!(proof_expiry(190, 190), None);
    assert_eq!(proof_expiry(195, 190), None);
}
