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
    pub record_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub kernel_id: u64,
    pub expires_at: i64,
}

/// Fresh observations after the independent polkit operation returned.
#[derive(Clone, Copy, Debug)]
pub(super) struct CurrentApproval {
    pub peer: Peer,
    pub proposal_digest: [u8; 32],
    pub record_digest: [u8; 32],
    pub policy_digest: [u8; 32],
    pub kernel_id: u64,
    pub now: i64,
    pub connected: bool,
}

impl PendingApproval {
    /// Consume one exact confirmation after independent administrator authorization.
    /// `acknowledged` states whether the human typed the separate irreversible
    /// phrase of this proposal. It never replaces any other check.
    pub(super) fn confirm(
        self,
        current: CurrentApproval,
        authorized: bool,
        acknowledged: bool,
    ) -> Option<ConsumedApproval> {
        (authorized && self.matches(current)).then_some(ConsumedApproval {
            pending: self,
            irreversible_ack: acknowledged,
        })
    }

    fn matches(&self, current: CurrentApproval) -> bool {
        current.connected
            && self.peer == current.peer
            && self.proposal_digest == current.proposal_digest
            && self.record_digest == current.record_digest
            && self.policy_digest == current.policy_digest
            && self.kernel_id == current.kernel_id
            && current.now < self.expires_at
    }
}

/// Polkit approved this exact requester and scope. pkcheck returns a decision,
/// without the identity of the administrator who authenticated.
pub(super) struct ConsumedApproval {
    pending: PendingApproval,
    irreversible_ack: bool,
}

impl ConsumedApproval {
    pub(super) fn check(&self, current: CurrentApproval) -> bool {
        self.pending.matches(current)
    }

    /// The only source of the signed irreversible acknowledgement.
    pub(super) fn irreversible_ack(&self) -> bool {
        self.irreversible_ack
    }
}

pub(super) fn proof_expiry(issued_sec: i64, displayed_expiry: i64) -> Option<i64> {
    let expiry = displayed_expiry.min(issued_sec.saturating_add(15));
    (expiry > issued_sec).then_some(expiry)
}

/// Parse the kernel's cgroup.events freezer state without accepting an
/// incomplete or conflicting capture.
pub(super) fn parse_frozen(events: &str) -> Option<bool> {
    parse_flag(events, "frozen ")
}

/// Parse whether live processes remain in the cgroup or below it, with the
/// same strictness as the freezer state.
pub(super) fn parse_populated(events: &str) -> Option<bool> {
    parse_flag(events, "populated ")
}

fn parse_flag(events: &str, name: &str) -> Option<bool> {
    if !events.ends_with('\n') {
        return None;
    }
    let mut values = events.lines().filter_map(|line| line.strip_prefix(name));
    let state = match values.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    values.next().is_none().then_some(state)
}

#[cfg(test)]
#[path = "authority_tests.rs"]
mod authority_tests;
