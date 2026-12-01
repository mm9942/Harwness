//! Exact scope of one pending human confirmation inside the Escalator.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Identities {
    pub escalator: u32,
    pub sentinel: u32,
    pub gateway: u32,
    pub approver: u32,
}

impl Identities {
    pub(super) fn valid(&self) -> bool {
        let uids = [self.escalator, self.sentinel, self.gateway, self.approver];
        !uids.contains(&0)
            && uids
                .iter()
                .enumerate()
                .all(|(i, uid)| !uids[..i].contains(uid))
    }

    pub(super) fn admits(&self, effective_uid: u32, peer_uid: u32) -> bool {
        self.valid() && effective_uid == self.escalator && peer_uid == self.approver
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Peer {
    pub uid: u32,
    pub pid: u32,
    pub start_ticks: u64,
}

/// Captured only after the peer and proposal have passed their initial checks.
pub(super) struct PendingApproval {
    pub peer: Peer,
    pub proposal_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub kernel_id: u64,
    pub expires_at: i64,
}

/// Fresh observations after the independent polkit operation returned.
#[derive(Clone, Copy, Debug)]
pub(super) struct CurrentApproval {
    pub peer: Peer,
    pub proposal_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub kernel_id: u64,
    pub now: i64,
    pub connected: bool,
    pub polkit_authorized: bool,
}

impl PendingApproval {
    /// Consume the one confirmation opportunity at the final dispatch fence.
    pub(super) fn confirm(self, current: CurrentApproval) -> bool {
        current.connected
            && current.polkit_authorized
            && self.peer == current.peer
            && self.proposal_digest == current.proposal_digest
            && self.policy_digest == current.policy_digest
            && self.kernel_id == current.kernel_id
            && current.now < self.expires_at
    }
}

/// Parse the kernel's cgroup.events freezer state without accepting an
/// incomplete or conflicting capture.
pub(super) fn parse_frozen(events: &str) -> Option<bool> {
    if !events.ends_with('\n') {
        return None;
    }
    let mut freezer = events
        .lines()
        .filter_map(|line| line.strip_prefix("frozen "));
    let state = match freezer.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    freezer.next().is_none().then_some(state)
}

#[cfg(test)]
#[path = "authority_tests.rs"]
mod authority_tests;
