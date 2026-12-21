//! Explicit offline migration. The live reader never interprets a legacy
//! journal. Approval covers both paths, the authenticated context, the exact
//! plaintext digests and the pinned minimum. A partial replacement can resume
//! only the same approved operation, without advancing either checkpoint.

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use super::super::child_info_outbox as sender;
use super::custody::{Custody, OVERHEAD, Role};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChildInfoJournal {
    Sender,
    Recipient,
}

/// A capability to approve a format conversion, never a delivery grant.
pub struct ChildInfoJournalReview {
    pub approval: ContentDigest,
    pub scope: ContentDigest,
    pub retained_revision: u64,
    pub records: usize,
    pub remaining: usize,
}

struct Set {
    files: PrivateDirectory,
    role: Option<Role>,
    records: BTreeMap<String, Zeroizing<Vec<u8>>>,
    legacy: BTreeSet<String>,
}

impl Set {
    fn read(
        mut files: PrivateDirectory,
        role: Option<Role>,
        scope: ContentDigest,
        legacy_allowed: bool,
    ) -> Result<Self, Error> {
        let names = match role {
            Some(kind) => {
                files.custody = Custody::existing(&files.root, kind, scope)?;
                if legacy_allowed
                    && files
                        .custody
                        .as_ref()
                        .is_some_and(|key| key.migration == [0; 32])
                {
                    // A normal provisioned store is never upgradeable from raw data.
                    return Err(Error::Conflict);
                }
                kind.records()
            }
            None => vec![(sender::FLOOR.into(), sender::MAX_FLOOR)],
        };
        let mut records = BTreeMap::new();
        let mut legacy = BTreeSet::new();
        for (name, limit) in names {
            let Some(wire) = files.raw_optional(&name, limit.saturating_add(OVERHEAD))? else {
                continue;
            };
            let bytes = if Custody::encrypted(&wire) {
                files
                    .custody
                    .as_ref()
                    .ok_or(Error::Storage)?
                    .open(&name, &wire, limit)?
            } else {
                if u64::try_from(wire.len()).map_or(true, |length| length > limit) {
                    return Err(Error::Storage);
                }
                if role.is_some() {
                    if !legacy_allowed {
                        return Err(Error::Storage);
                    }
                    legacy.insert(name.clone());
                }
                wire
            };
            records.insert(name, Zeroizing::new(bytes));
        }
        Ok(Self {
            files,
            role,
            records,
            legacy,
        })
    }

    fn get(&self, name: &str) -> Option<&[u8]> {
        self.records.get(name).map(|value| value.as_slice())
    }

    fn required(&self, name: &str) -> Result<&[u8], Error> {
        self.get(name).ok_or(Error::Storage)
    }

    fn commitment(&self) -> Result<ContentDigest, Error> {
        let root = ContentDigest::of(self.files.root.as_os_str().as_encoded_bytes());
        let rows: Vec<_> = self
            .records
            .iter()
            .map(|(name, bytes)| (name, ContentDigest::of(bytes.as_slice())))
            .collect();
        let wire = serde_json::to_vec(&(root, rows)).map_err(|_| Error::Storage)?;
        Ok(ContentDigest::of(&wire))
    }

    fn admits(&self, approval: ContentDigest) -> bool {
        self.files
            .custody
            .as_ref()
            .is_none_or(|key| &key.migration == approval.as_bytes())
    }

    fn install(&mut self, review: &ChildInfoJournalReview) -> Result<(), Error> {
        let Some(role) = self.role else { return Ok(()) };
        self.files.check_location()?;
        if self.files.custody.is_none() {
            self.files.custody = Some(Custody::create(
                &self.files.root,
                role,
                review.scope,
                Some(review.approval),
            )?);
        }
        for (name, limit) in role.records() {
            let expected = self.get(&name);
            if self.legacy.contains(&name) {
                if self.files.raw_optional(&name, limit)?.as_deref() != expected {
                    return Err(Error::Conflict);
                }
                self.files
                    .write(&name, expected.ok_or(Error::Conflict)?, limit)?;
            }
            if self.files.read_optional(&name, limit)?.as_deref() != expected {
                return Err(Error::Uncertain);
            }
        }
        self.files.sync()
    }
}

fn verify_receiver(journal: &Set, floor: &Set, scope: ContentDigest) -> Result<u64, Error> {
    let bytes = journal.required(STATE)?;
    let state: State = serde_json::from_slice(bytes).map_err(|_| Error::Storage)?;
    state.check(scope)?;
    let proof: retained::Floor =
        serde_json::from_slice(floor.required(FLOOR)?).map_err(|_| Error::Storage)?;
    let head = proof.checkpoint();
    if head.scope != scope
        || head.state.as_bytes() == &[0; 32]
        || state.checkpoint(bytes) != head && state.previous != Some(head)
    {
        return Err(Error::Conflict);
    }
    proof.check_upgrade(|name| floor.get(name))?;
    if let Some(bytes) = floor.get(CHILD_INFO_RECOVERY_FLOOR) {
        let saved: ChildInfoRecoveryFloor =
            serde_json::from_slice(bytes).map_err(|_| Error::Storage)?;
        saved.check(&state, u64::MAX)?;
    }
    if let Some(bytes) = journal.get(CHILD_INFO_REFERENCES) {
        let references: ChildInfoReferences =
            serde_json::from_slice(bytes).map_err(|_| Error::Storage)?;
        references.check(scope)?;
        for row in references.proofs {
            if let Some(slot) = row.slot
                && let Some(wire) = journal.get(&child_info_slot(slot))
                && ContentDigest::of(wire) != row.frame
            {
                return Err(Error::Conflict);
            }
        }
    }
    for (name, bytes) in &journal.records {
        if name.ends_with(".bin") {
            SealedControlFrame::decode(bytes.as_slice()).map_err(|_| Error::Storage)?;
        }
    }
    Ok(head.next_sequence)
}

impl ChildInfoJournal {
    /// Validate every bounded record including the independent recovery
    /// metadata. Does not advance a retained predecessor or recover a send.
    pub fn verify(self, journal: &Path, floor: &Path, scope: ContentDigest) -> Result<(), Error> {
        self.inspect(journal, floor, scope, None, || true, false)
            .map(|_| ())
    }

    /// Hold both writer locks. With no approval only return the commitments.
    /// No grant, message, receipt, clock, lease or sequence is created here.
    pub fn migrate(
        self,
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
        approval: Option<ContentDigest>,
        current: impl Fn() -> bool,
    ) -> Result<ChildInfoJournalReview, Error> {
        self.inspect(journal, floor, scope, approval, current, true)
    }

    fn inspect(
        self,
        journal: &Path,
        floor: &Path,
        scope: ContentDigest,
        approval: Option<ContentDigest>,
        current: impl Fn() -> bool,
        legacy_allowed: bool,
    ) -> Result<ChildInfoJournalReview, Error> {
        if scope.as_bytes() == &[0; 32] || !current() {
            return Err(Error::NotAdmitted);
        }
        let (journal, floor) = separate_paths(journal, floor)?;
        let floor = PrivateDirectory::open(&floor)?;
        let _floor = floor.lock()?;
        let journal = PrivateDirectory::open(&journal)?;
        journal.require_distinct(&floor)?;
        let _journal = journal.lock()?;
        let (purpose, initial, authority, proofs) = match self {
            Self::Sender => ("sender", sender::INITIALIZING, Role::Sender, None),
            Self::Recipient => (
                "recipient",
                INITIALIZING,
                Role::Recipient,
                Some(Role::Receipts),
            ),
        };
        if floor.raw_optional(initial, 1024)?.is_some() {
            return Err(Error::Uncertain);
        }
        let mut journal = Set::read(journal, Some(authority), scope, legacy_allowed)?;
        let mut floor = Set::read(floor, proofs, scope, legacy_allowed)?;
        let retained_revision = match self {
            Self::Sender => sender::check_upgrade(
                journal.required(sender::STATE)?,
                floor.required(sender::FLOOR)?,
                scope,
            )?,
            Self::Recipient => verify_receiver(&journal, &floor, scope)?,
        };
        let tag = ContentDigest::of(
            &serde_json::to_vec(&(
                "harw.child-info.storage-migration/v1",
                purpose,
                scope,
                journal.commitment()?,
                floor.commitment()?,
            ))
            .map_err(|_| Error::Storage)?,
        );
        if !current() || legacy_allowed && (!journal.admits(tag) || !floor.admits(tag)) {
            return Err(Error::Conflict);
        }
        let mut review = ChildInfoJournalReview {
            approval: tag,
            scope,
            retained_revision,
            records: journal.records.len() + floor.records.len(),
            remaining: journal.legacy.len() + floor.legacy.len(),
        };
        if let Some(expected) = approval {
            if !legacy_allowed || tag != expected {
                return Err(Error::Conflict);
            }
            journal.install(&review)?;
            if !current() {
                return Err(Error::Uncertain);
            }
            floor.install(&review)?;
            if !current() {
                return Err(Error::Uncertain);
            }
            review.remaining = 0;
        }
        Ok(review)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{SealedChildInfoOutbox, SealedChildInfoOutboxStatus};
    use super::*;
    use std::{cell::Cell, fs};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn legacy_recipient(journal: &Path, floor: &Path, scope: ContentDigest) -> Result<(), Error> {
        let (files, _) = PrivateDirectory::create(journal)?;
        let (receipt, _) = PrivateDirectory::create(floor)?;
        let state = State {
            version: VERSION,
            scope,
            next_sequence: 0,
            previous: None,
            observed_at_ms: 0,
            live: Vec::new(),
        };
        write_floor(&receipt, write_state(&files, &state)?)
    }

    #[test]
    fn only_a_reviewed_matching_pair_can_resume_a_partial_upgrade() -> TestResult {
        let root = tempfile::tempdir()?;
        let journal = root.path().join("journal");
        let floor = root.path().join("independent");
        let scope = ContentDigest::of(b"recipient");
        legacy_recipient(&journal, &floor, scope)?;
        let role = ChildInfoJournal::Recipient;
        let old_floor = fs::read(floor.join(FLOOR))?;
        let old = fs::read(journal.join(STATE))?;
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        assert!(role.verify(&journal, &floor, scope).is_err());
        let preview = role.migrate(&journal, &floor, scope, None, || true)?;
        assert_eq!(preview.remaining, 2);
        assert!(
            role.migrate(&journal, &floor, scope, Some(scope), || true)
                .is_err()
        );
        assert_eq!(fs::read(journal.join(STATE))?, old);
        assert_eq!(fs::read(floor.join(FLOOR))?, old_floor);
        let calls = Cell::new(0);
        let result = role.migrate(&journal, &floor, scope, Some(preview.approval), || {
            calls.set(calls.get() + 1);
            calls.get() <= 2
        });
        assert_eq!(result.err(), Some(Error::Uncertain));
        assert_ne!(fs::read(journal.join(STATE))?, old);
        assert_eq!(fs::read(floor.join(FLOOR))?, old_floor);
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        let retry = role.migrate(&journal, &floor, scope, None, || true)?;
        assert_eq!(retry.approval, preview.approval);
        assert_eq!(retry.remaining, 1);
        let done = role.migrate(&journal, &floor, scope, Some(retry.approval), || true)?;
        assert_eq!(done.remaining, 0);
        assert_ne!(fs::read(floor.join(FLOOR))?, old_floor);
        role.verify(&journal, &floor, scope)?;
        let retained = SealedDeliveryLedger::reopen(&journal, &floor, scope)?;
        assert_eq!(retained.journal.checkpoint()?.next_sequence, 0);
        assert_eq!(retained.journal.files.read(STATE, MAX_BYTES)?, old);
        assert_eq!(retained.floor.read(FLOOR, MAX_FLOOR_BYTES)?, old_floor);
        // A byte from another protected role cannot substitute for a ledger.
        fs::write(journal.join(STATE), fs::read(floor.join(FLOOR))?)?;
        assert!(retained.journal.checkpoint().is_err());
        Ok(())
    }

    #[test]
    fn outbox_migration_never_accepts_a_missing_or_changed_checkpoint() -> TestResult {
        let root = tempfile::tempdir()?;
        let journal = root.path().join("journal");
        let floor = root.path().join("authority");
        let scope = ContentDigest::of(b"sender");
        let (raw, _) = PrivateDirectory::create(&journal)?;
        let (owner, _) = PrivateDirectory::create(&floor)?;
        let bytes = serde_json::to_vec(&serde_json::json!({
            "scope": scope, "revision": 0, "predecessor": null, "pending": null, "next_sequence": 0,
        }))?;
        raw.write(sender::STATE, &bytes, sender::MAX_STATE)?;
        let role = ChildInfoJournal::Sender;
        assert!(
            role.migrate(&journal, &floor, scope, None, || true)
                .is_err()
        );
        let checkpoint = |digest| {
            serde_json::to_vec(&sender::SealedChildInfoOutboxCheckpoint {
                scope,
                revision: 0,
                state: digest,
            })
        };
        owner.write(sender::FLOOR, &checkpoint(scope)?, sender::MAX_FLOOR)?;
        assert!(
            role.migrate(&journal, &floor, scope, None, || true)
                .is_err()
        );
        let retained = checkpoint(ContentDigest::of(&bytes))?;
        owner.write(sender::FLOOR, &retained, sender::MAX_FLOOR)?;
        let review = role.migrate(&journal, &floor, scope, None, || true)?;
        assert_eq!(review.remaining, 1);
        assert!(SealedChildInfoOutbox::reopen(&journal, &floor, scope).is_err());
        role.migrate(&journal, &floor, scope, Some(review.approval), || true)?;
        assert_eq!(fs::read(floor.join(sender::FLOOR))?, retained);
        assert_ne!(fs::read(journal.join(sender::STATE))?, bytes);
        role.verify(&journal, &floor, scope)?;
        let outbox = SealedChildInfoOutbox::reopen(&journal, &floor, scope)?;
        assert_eq!(outbox.status()?, SealedChildInfoOutboxStatus::Empty);
        raw.write(sender::STATE, &bytes, sender::MAX_STATE)?;
        assert!(outbox.status().is_err());
        Ok(())
    }

    #[test]
    fn opening_rejects_cross_path_rollback_and_lost_or_replaced_custody() -> TestResult {
        let root = tempfile::tempdir()?;
        let journal = root.path().join("recipient");
        let floor = root.path().join("floor");
        let scope = ContentDigest::of(b"context");
        let ledger = SealedDeliveryLedger::initialize_unpublished(&journal, &floor, scope)?;
        let files = &ledger.journal.files;
        let original = fs::read(journal.join(STATE))?;
        let bytes = files.read(STATE, MAX_BYTES)?;
        assert!(Custody::encrypted(&original));
        assert!(!original.windows(bytes.len()).any(|window| window == bytes));
        files.write(STATE, &bytes, MAX_BYTES)?;
        assert_ne!(original, fs::read(journal.join(STATE))?);
        assert!(
            SealedDeliveryLedger::reopen(&journal, &floor, ContentDigest::of(b"other")).is_err()
        );
        assert!(
            ChildInfoJournal::Recipient
                .migrate(&journal, &floor, scope, None, || true)
                .is_err()
        );
        let key = root.path().join(format!(
            ".harw-child-info-{}.key",
            ContentDigest::of(journal.as_os_str().as_encoded_bytes())
        ));
        let saved = root.path().join("saved");
        fs::hard_link(&key, &saved)?;
        assert!(ledger.journal.checkpoint().is_err());
        fs::remove_file(&saved)?;
        assert!(ledger.journal.checkpoint().is_ok());
        fs::rename(&key, &saved)?;
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        assert!(SealedDeliveryLedger::initialize_unpublished(&journal, &floor, scope).is_err());
        assert!(!key.exists());
        fs::copy(&saved, &key)?;
        assert!(ledger.journal.checkpoint().is_err());
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_ok());
        let mut changed = fs::read(&key)?;
        *changed.last_mut().ok_or(Error::Storage)? ^= 1;
        fs::write(&key, changed)?;
        assert!(SealedDeliveryLedger::reopen(&journal, &floor, scope).is_err());
        Ok(())
    }
}
