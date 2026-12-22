//! Budgets charged before a sealed message reaches signature verification.
//!
//! Every key comes from the authenticated transport or from the owner's own
//! grant. Header fields of an unverified frame never select a budget, so a
//! forged sender cannot exhaust the budget of another one.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use harw_protocol::e2ee::MAX_SEALED_CONTROL_FRAME_BYTES;
use harw_types::ContentDigest;

use super::{InternalProbeIntake, MAX_PEERS};

const SENDER_BURST: u64 = 32;
const SENDER_PER_SECOND: u64 = 1;
const TENANT_MESSAGES: u64 = 256;
const TENANT_MESSAGES_PER_SECOND: u64 = 8;
const TENANT_BYTES: u64 = 8 * 1024 * 1024;
const TENANT_BYTES_PER_SECOND: u64 = 256 * 1024;
const MAX_TRACKED: usize = 4 * MAX_PEERS;
const MAX_FRAME: u64 = MAX_SEALED_CONTROL_FRAME_BYTES as u64;

// One sender alone must never drain the tenant it belongs to.
const _: () = assert!(
    SENDER_BURST * MAX_FRAME < TENANT_BYTES
        && SENDER_BURST < TENANT_MESSAGES
        && SENDER_PER_SECOND * MAX_FRAME < TENANT_BYTES_PER_SECOND
        && SENDER_PER_SECOND < TENANT_MESSAGES_PER_SECOND
);

#[derive(Clone, Copy)]
struct Budget {
    capacity: u64,
    per_second: u64,
}

const SENDER: Budget = Budget {
    capacity: SENDER_BURST,
    per_second: SENDER_PER_SECOND,
};
const MESSAGES: Budget = Budget {
    capacity: TENANT_MESSAGES,
    per_second: TENANT_MESSAGES_PER_SECOND,
};
const BYTES: Budget = Budget {
    capacity: TENANT_BYTES,
    per_second: TENANT_BYTES_PER_SECOND,
};
/// One node can send on 16 mailboxes and polls each of them every two seconds.
const RECEIPTS: Budget = Budget {
    capacity: 32,
    per_second: 8,
};

struct Bucket {
    available: u64,
    refilled: Instant,
}

impl Bucket {
    fn full(budget: Budget, now: Instant) -> Self {
        Self {
            available: budget.capacity,
            refilled: now,
        }
    }

    /// Whole elapsed seconds and the amount available after them.
    fn at(&self, budget: Budget, now: Instant) -> (u64, u64) {
        let seconds = now.saturating_duration_since(self.refilled).as_secs();
        let available = self
            .available
            .saturating_add(seconds.saturating_mul(budget.per_second))
            .min(budget.capacity);
        (seconds, available)
    }

    fn available(&self, budget: Budget, now: Instant) -> u64 {
        self.at(budget, now).1
    }

    fn charge(&mut self, budget: Budget, amount: u64, now: Instant) {
        let (seconds, available) = self.at(budget, now);
        self.available = available.saturating_sub(amount);
        // Keep the started second, otherwise frequent calls never refill.
        self.refilled = self
            .refilled
            .checked_add(Duration::from_secs(seconds))
            .unwrap_or(now);
    }

    fn is_full(&self, budget: Budget, now: Instant) -> bool {
        self.available(budget, now) == budget.capacity
    }
}

struct TenantBuckets {
    messages: Bucket,
    bytes: Bucket,
}

impl TenantBuckets {
    fn is_full(&self, now: Instant) -> bool {
        self.messages.is_full(MESSAGES, now) && self.bytes.is_full(BYTES, now)
    }
}

#[derive(Default)]
struct Buckets {
    senders: HashMap<[u8; 32], Bucket>,
    /// `None` is the one bucket shared by all routes without a tenant.
    tenants: HashMap<Option<ContentDigest>, TenantBuckets>,
    /// Receipt lookups per sender. They never use up a message budget.
    receipts: HashMap<[u8; 32], Bucket>,
}

impl Buckets {
    fn check(
        &self,
        sender: &[u8; 32],
        tenant: &Option<ContentDigest>,
        bytes: u64,
        now: Instant,
    ) -> Result<(), IntakeLimit> {
        // An unknown key has not used anything yet.
        let left = |bucket: Option<&Bucket>, budget: Budget| {
            bucket.map_or(budget.capacity, |bucket| bucket.available(budget, now))
        };
        let tenant = self.tenants.get(tenant);
        if left(self.senders.get(sender), SENDER) == 0 {
            return Err(IntakeLimit::SenderRate);
        }
        if left(tenant.map(|tenant| &tenant.messages), MESSAGES) == 0 {
            return Err(IntakeLimit::TenantMessages);
        }
        if left(tenant.map(|tenant| &tenant.bytes), BYTES) < bytes {
            return Err(IntakeLimit::TenantBytes);
        }
        Ok(())
    }
}

/// Why a message was refused. The label is safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IntakeLimit {
    SenderRate,
    TenantMessages,
    TenantBytes,
    ReceiptRate,
    Unavailable,
}

impl IntakeLimit {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::SenderRate => "sender_rate",
            Self::TenantMessages => "tenant_messages",
            Self::TenantBytes => "tenant_bytes",
            Self::ReceiptRate => "receipt_rate",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Shared by every connection of one intake, so reconnecting resets nothing.
#[derive(Default)]
pub(super) struct IntakeLimits {
    buckets: Mutex<Buckets>,
    /// Refusals in the declaration order of `IntakeLimit`.
    refused: [AtomicU64; 5],
}

/// Refused sealed messages and receipt lookups since this intake was created.
/// The totals name neither a peer nor a tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SealedIntakeRefusals {
    pub sender_rate: u64,
    pub tenant_messages: u64,
    pub tenant_bytes: u64,
    pub receipt_rate: u64,
    pub unavailable: u64,
}

impl InternalProbeIntake {
    /// Totals shared by the direct and the broker route of this intake.
    #[must_use]
    pub fn sealed_intake_refusals(&self) -> SealedIntakeRefusals {
        self.intake_limits.refusals()
    }
}

impl IntakeLimits {
    /// Charge one message, or refuse it without charging any budget.
    /// `sender` must be the verified transport key fingerprint.
    pub(super) fn admit(
        &self,
        sender: [u8; 32],
        tenant: Option<ContentDigest>,
        bytes: usize,
        now: Instant,
    ) -> Result<(), IntakeLimit> {
        self.charge_message(sender, tenant, bytes, now)
            .inspect_err(|limit| self.count(*limit))
    }

    /// Charge one receipt lookup. `sender` must be the verified transport key
    /// fingerprint. Message and tenant budgets are neither read nor charged.
    pub(super) fn admit_receipt(&self, sender: [u8; 32], now: Instant) -> Result<(), IntakeLimit> {
        self.charge_receipt(sender, now)
            .inspect_err(|limit| self.count(*limit))
    }

    fn count(&self, limit: IntakeLimit) {
        self.refused[limit as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn refusals(&self) -> SealedIntakeRefusals {
        let total = |limit: IntakeLimit| self.refused[limit as usize].load(Ordering::Relaxed);
        SealedIntakeRefusals {
            sender_rate: total(IntakeLimit::SenderRate),
            tenant_messages: total(IntakeLimit::TenantMessages),
            tenant_bytes: total(IntakeLimit::TenantBytes),
            receipt_rate: total(IntakeLimit::ReceiptRate),
            unavailable: total(IntakeLimit::Unavailable),
        }
    }

    fn charge_receipt(&self, sender: [u8; 32], now: Instant) -> Result<(), IntakeLimit> {
        let mut buckets = self.buckets.lock().map_err(|_| IntakeLimit::Unavailable)?;
        let receipts = &mut buckets.receipts;
        if receipts
            .get(&sender)
            .is_some_and(|bucket| bucket.available(RECEIPTS, now) == 0)
        {
            return Err(IntakeLimit::ReceiptRate);
        }
        if !has_room(receipts, &sender, |bucket| bucket.is_full(RECEIPTS, now)) {
            return Err(IntakeLimit::Unavailable);
        }
        receipts
            .entry(sender)
            .or_insert_with(|| Bucket::full(RECEIPTS, now))
            .charge(RECEIPTS, 1, now);
        Ok(())
    }

    fn charge_message(
        &self,
        sender: [u8; 32],
        tenant: Option<ContentDigest>,
        bytes: usize,
        now: Instant,
    ) -> Result<(), IntakeLimit> {
        let bytes = u64::try_from(bytes).map_err(|_| IntakeLimit::TenantBytes)?;
        let mut buckets = self.buckets.lock().map_err(|_| IntakeLimit::Unavailable)?;
        let buckets = &mut *buckets;
        buckets.check(&sender, &tenant, bytes, now)?;
        let sender_room = has_room(&mut buckets.senders, &sender, |bucket| {
            bucket.is_full(SENDER, now)
        });
        let tenant_room = has_room(&mut buckets.tenants, &tenant, |tenant| tenant.is_full(now));
        if !sender_room || !tenant_room {
            return Err(IntakeLimit::Unavailable);
        }
        buckets
            .senders
            .entry(sender)
            .or_insert_with(|| Bucket::full(SENDER, now))
            .charge(SENDER, 1, now);
        let tenant = buckets
            .tenants
            .entry(tenant)
            .or_insert_with(|| TenantBuckets {
                messages: Bucket::full(MESSAGES, now),
                bytes: Bucket::full(BYTES, now),
            });
        tenant.messages.charge(MESSAGES, 1, now);
        tenant.bytes.charge(BYTES, bytes, now);
        Ok(())
    }

    /// Whether one frame of the maximum size would currently fit, including
    /// room to track a new key. This is a hint only. It charges nothing and
    /// neither remembers nor forgets a key, and a refusal is not counted.
    pub(super) fn ready(
        &self,
        sender: [u8; 32],
        tenant: Option<ContentDigest>,
        now: Instant,
    ) -> bool {
        self.buckets.lock().is_ok_and(|buckets| {
            buckets.check(&sender, &tenant, MAX_FRAME, now).is_ok()
                && can_track(&buckets.senders, &sender, |bucket| {
                    bucket.is_full(SENDER, now)
                })
                && can_track(&buckets.tenants, &tenant, |tenant| tenant.is_full(now))
        })
    }
}

/// Whether `has_room` would succeed, without forgetting any bucket.
fn can_track<K: Eq + Hash, V>(map: &HashMap<K, V>, key: &K, is_full: impl Fn(&V) -> bool) -> bool {
    map.contains_key(key) || map.len() < MAX_TRACKED || map.values().any(is_full)
}

/// Forgetting a completely refilled bucket is the same as keeping it.
fn has_room<K: Eq + Hash, V>(
    map: &mut HashMap<K, V>,
    key: &K,
    is_full: impl Fn(&V) -> bool,
) -> bool {
    if map.contains_key(key) || map.len() < MAX_TRACKED {
        return true;
    }
    map.retain(|_, bucket| !is_full(bucket));
    map.len() < MAX_TRACKED
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: usize = MAX_SEALED_CONTROL_FRAME_BYTES;

    fn sender(index: u64) -> [u8; 32] {
        *ContentDigest::of(&index.to_be_bytes()).as_bytes()
    }

    #[test]
    fn an_exhausted_sender_leaves_its_tenant_open_for_others() {
        let limits = IntakeLimits::default();
        let tenant = Some(ContentDigest::of(b"tenant"));
        let now = Instant::now();
        for _ in 0..SENDER_BURST {
            assert_eq!(limits.admit(sender(1), tenant, FRAME, now), Ok(()));
        }
        assert_eq!(
            limits.admit(sender(1), tenant, 1, now),
            Err(IntakeLimit::SenderRate)
        );
        assert!(!limits.ready(sender(1), tenant, now));
        assert!(limits.ready(sender(2), tenant, now));
        assert_eq!(limits.admit(sender(2), tenant, FRAME, now), Ok(()));
    }

    #[test]
    fn a_refusal_charges_no_budget() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let tenant = Some(ContentDigest::of(b"tenant"));
        let now = Instant::now();
        let too_much = usize::try_from(TENANT_BYTES + 1).unwrap_or(usize::MAX);
        for _ in 0..2 * SENDER_BURST {
            assert_eq!(
                limits.admit(sender(1), tenant, too_much, now),
                Err(IntakeLimit::TenantBytes)
            );
        }
        for _ in 0..SENDER_BURST {
            limits.admit(sender(1), tenant, 1, now)?;
        }
        for _ in 0..2 * TENANT_MESSAGES {
            assert_eq!(
                limits.admit(sender(1), tenant, 1, now),
                Err(IntakeLimit::SenderRate)
            );
        }
        // Only the admitted messages count against the tenant.
        for index in 0..TENANT_MESSAGES - SENDER_BURST {
            limits.admit(sender(2 + index), tenant, 1, now)?;
        }
        assert_eq!(
            limits.admit(sender(1_000), tenant, 1, now),
            Err(IntakeLimit::TenantMessages)
        );
        Ok(())
    }

    #[test]
    fn maximum_frames_reach_the_byte_cap_before_the_message_cap() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        let frames = TENANT_BYTES / MAX_FRAME;
        assert!(frames < TENANT_MESSAGES);
        for index in 0..frames {
            limits.admit(sender(index), None, FRAME, now)?;
        }
        assert_eq!(
            limits.admit(sender(frames), None, FRAME, now),
            Err(IntakeLimit::TenantBytes)
        );
        assert!(!limits.ready(sender(frames), None, now));
        assert!(limits.ready(sender(frames), Some(ContentDigest::of(b"other")), now));
        Ok(())
    }

    #[test]
    fn whole_seconds_refill_and_a_started_second_is_kept() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        for _ in 0..SENDER_BURST {
            limits.admit(sender(1), None, 1, now)?;
        }
        let early = now + Duration::from_millis(999);
        assert_eq!(
            limits.admit(sender(1), None, 1, early),
            Err(IntakeLimit::SenderRate)
        );
        limits.admit(sender(1), None, 1, now + Duration::from_millis(1_500))?;
        limits.admit(sender(1), None, 1, now + Duration::from_secs(2))?;
        assert!(!limits.ready(sender(1), None, now + Duration::from_secs(2)));
        let later = now + Duration::from_secs(2 + SENDER_BURST);
        for _ in 0..SENDER_BURST {
            limits.admit(sender(1), None, 1, later)?;
        }
        assert!(limits.admit(sender(1), None, 1, later).is_err());
        Ok(())
    }

    #[test]
    fn a_readiness_peek_neither_charges_nor_remembers() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        for _ in 0..2 * SENDER_BURST {
            assert!(limits.ready(sender(1), None, now));
        }
        assert!(
            limits
                .buckets
                .lock()
                .is_ok_and(|buckets| buckets.senders.is_empty() && buckets.tenants.is_empty())
        );
        for _ in 0..SENDER_BURST {
            limits.admit(sender(1), None, 1, now)?;
        }
        Ok(())
    }

    #[test]
    fn routes_without_a_tenant_share_one_bucket() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        for index in 0..TENANT_MESSAGES {
            limits.admit(sender(index), None, 1, now)?;
        }
        assert_eq!(
            limits.admit(sender(TENANT_MESSAGES), None, 1, now),
            Err(IntakeLimit::TenantMessages)
        );
        limits.admit(
            sender(TENANT_MESSAGES),
            Some(ContentDigest::of(b"tenant")),
            1,
            now,
        )
    }

    #[test]
    fn a_full_table_refuses_new_keys_until_old_buckets_refilled() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        let tenants = [ContentDigest::of(b"first"), ContentDigest::of(b"second")];
        for index in 0..MAX_TRACKED {
            let tenant = Some(tenants[index % tenants.len()]);
            let index = u64::try_from(index).unwrap_or(u64::MAX);
            limits.admit(sender(index), tenant, 1, now)?;
        }
        let late = sender(u64::MAX);
        assert_eq!(
            limits.admit(late, Some(tenants[0]), 1, now),
            Err(IntakeLimit::Unavailable)
        );
        // The probe must refuse too, otherwise the frame is sent in vain.
        assert!(!limits.ready(late, Some(tenants[0]), now));
        // A key that is already tracked is not affected.
        assert!(limits.ready(sender(0), Some(tenants[0]), now));
        limits.admit(sender(0), Some(tenants[0]), 1, now)?;
        let refilled = now + Duration::from_secs(2);
        assert!(limits.ready(late, Some(tenants[0]), refilled));
        // The peek leaves forgetting old buckets to the next admission.
        assert!(
            limits
                .buckets
                .lock()
                .is_ok_and(|buckets| buckets.senders.len() == MAX_TRACKED)
        );
        limits.admit(late, Some(tenants[0]), 1, refilled)
    }

    #[test]
    fn receipt_lookups_and_messages_use_separate_budgets() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let tenant = Some(ContentDigest::of(b"tenant"));
        let now = Instant::now();
        for _ in 0..RECEIPTS.capacity {
            limits.admit_receipt(sender(1), now)?;
        }
        assert_eq!(
            limits.admit_receipt(sender(1), now),
            Err(IntakeLimit::ReceiptRate)
        );
        limits.admit_receipt(sender(2), now)?;
        // The complete message budget is still there, and the reverse.
        for _ in 0..SENDER_BURST {
            limits.admit(sender(1), tenant, 1, now)?;
        }
        for _ in 0..SENDER_BURST {
            limits.admit(sender(3), tenant, 1, now)?;
        }
        assert_eq!(
            limits.admit(sender(3), tenant, 1, now),
            Err(IntakeLimit::SenderRate)
        );
        limits.admit_receipt(sender(3), now)?;

        let early = now + Duration::from_millis(999);
        assert_eq!(
            limits.admit_receipt(sender(1), early),
            Err(IntakeLimit::ReceiptRate)
        );
        let later = now + Duration::from_secs(1);
        for _ in 0..RECEIPTS.per_second {
            limits.admit_receipt(sender(1), later)?;
        }
        assert_eq!(
            limits.admit_receipt(sender(1), later),
            Err(IntakeLimit::ReceiptRate)
        );
        Ok(())
    }

    #[test]
    fn a_full_receipt_table_refuses_only_new_keys() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let now = Instant::now();
        for index in 0..MAX_TRACKED {
            limits.admit_receipt(sender(u64::try_from(index).unwrap_or(u64::MAX)), now)?;
        }
        let late = sender(u64::MAX);
        assert_eq!(
            limits.admit_receipt(late, now),
            Err(IntakeLimit::Unavailable)
        );
        limits.admit_receipt(sender(0), now)?;
        // Messages have their own table.
        limits.admit(late, None, 1, now)?;
        limits.admit_receipt(late, now + Duration::from_secs(1))
    }

    #[test]
    fn every_refusal_counts_once_in_its_own_class() -> Result<(), IntakeLimit> {
        let limits = IntakeLimits::default();
        let tenant = Some(ContentDigest::of(b"tenant"));
        let now = Instant::now();
        let mut expected = SealedIntakeRefusals::default();
        assert_eq!(limits.refusals(), expected);

        let too_much = usize::try_from(TENANT_BYTES + 1).unwrap_or(usize::MAX);
        assert!(limits.admit(sender(0), tenant, too_much, now).is_err());
        expected.tenant_bytes += 1;
        assert_eq!(limits.refusals(), expected);

        for _ in 0..SENDER_BURST {
            limits.admit(sender(0), tenant, 1, now)?;
        }
        assert!(limits.admit(sender(0), tenant, 1, now).is_err());
        expected.sender_rate += 1;
        assert_eq!(limits.refusals(), expected);

        for index in 0..TENANT_MESSAGES - SENDER_BURST {
            limits.admit(sender(1 + index), tenant, 1, now)?;
        }
        let other = sender(u64::MAX);
        assert!(limits.admit(other, tenant, 1, now).is_err());
        expected.tenant_messages += 1;
        assert_eq!(limits.refusals(), expected);

        for _ in 0..RECEIPTS.capacity {
            limits.admit_receipt(sender(0), now)?;
        }
        assert!(limits.admit_receipt(sender(0), now).is_err());
        expected.receipt_rate += 1;
        assert_eq!(limits.refusals(), expected);

        for index in 1..MAX_TRACKED {
            limits.admit_receipt(sender(u64::try_from(index).unwrap_or(u64::MAX)), now)?;
        }
        assert!(limits.admit_receipt(other, now).is_err());
        expected.unavailable += 1;
        assert_eq!(limits.refusals(), expected);

        // A hint is not a refusal.
        assert!(!limits.ready(sender(0), tenant, now));
        assert!(!limits.ready(other, tenant, now));
        assert_eq!(limits.refusals(), expected);
        Ok(())
    }
}
