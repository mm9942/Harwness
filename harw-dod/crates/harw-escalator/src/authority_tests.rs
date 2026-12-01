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
        policy_digest: POLICY,
        kernel_id: 184,
        expires_at: 20,
    }
}

fn current() -> CurrentApproval {
    CurrentApproval {
        peer: APPROVER,
        proposal_digest: DIGEST,
        policy_digest: POLICY,
        kernel_id: 184,
        now: 19,
        connected: true,
        polkit_authorized: true,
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
    assert!(pending().confirm(before));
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
        CurrentApproval {
            polkit_authorized: false,
            ..before
        },
    ] {
        assert!(
            !pending().confirm(stale),
            "changed approval input: {stale:?}"
        );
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
