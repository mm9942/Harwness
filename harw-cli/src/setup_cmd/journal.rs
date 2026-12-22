//! Small owner-only intent and evidence journal for the time before there
//! is a runtime. One lock, one canonical receipt per exact approved step.
//! No request arguments, provider URLs, credentials or diagnostic strings.

use std::{
    ffi::OsStr,
    fs::{File, TryLockError},
    io,
    os::fd::AsFd as _,
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, atomic::write_atomic_at_checked,
    ensure_private_regular, entry_type_at, mkdir_at, open_dir_at, read_dir_names, same_file_at,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::{
    bootstrap::Image,
    flow::{Evidence, Goal, Review, adapter, now},
    local::{CHANGED, Identity, STORAGE, Site, private, read, regular},
};

pub(super) const DIR: &str = ".setup-receipts-v1";
const MAX_RECEIPTS: usize = 512;
const LIMIT: u64 = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Admitted,
    Verified,
    Blocked,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) review: Review,
    pub(super) root: Identity,
    pub(super) proof: Option<ContentDigest>,
    pub(super) installation: Option<ContentDigest>,
    pub(super) image: Option<Image>,
    pub(super) phase: Phase,
    pub(super) observed: i64,
    pub(super) evidence: Evidence,
}

impl Receipt {
    pub(super) fn new(review: Review, root: Identity, proof: Option<ContentDigest>) -> Self {
        Self {
            review,
            root,
            proof,
            installation: None,
            image: None,
            phase: Phase::Admitted,
            observed: now(),
            evidence: Evidence::Uncertain,
        }
    }

    pub(super) fn finish(&mut self, evidence: Evidence) {
        self.evidence = evidence;
        self.observed = now();
        self.phase = if evidence.verified() {
            Phase::Verified
        } else {
            Phase::Blocked
        };
    }

    // A verified, syntactically valid receipt for one step must never be
    // accepted as evidence for another. Pending work has no endpoint verdict.
    fn consistent_evidence(&self) -> bool {
        match self.phase {
            Phase::Admitted => self.evidence == Evidence::Uncertain,
            phase => adapter(self.review.goal).accepts(phase, self.evidence),
        }
    }

    fn validate(&self, site: &Site, root: &File, id: ContentDigest) -> Result<(), String> {
        if self.review.version != 1
            || self.review.scope != site.scope
            || self.review.id()? != id
            || self.root != Identity::read(root)?
            || self.review.root.is_some_and(|r| r != self.root)
            || self.observed < self.review.issued
            || self.observed > now()
            || !self.consistent_evidence()
            || self.image.is_some() && self.review.goal != Goal::Bootstrap
            || self.installation.is_some()
                != (self.phase == Phase::Verified && self.review.goal == Goal::Bootstrap)
            // Without an effect there is no approval and thus no proof.
            || self.proof.is_some()
                != (adapter(self.review.goal).needs_proof() && !self.review.satisfied)
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

pub(super) struct Journal<'a> {
    pub(super) site: &'a Site,
    id: ContentDigest,
    pub(super) root: File,
    pub(super) dir: File,
}

impl<'a> Journal<'a> {
    /// Lookup never creates a directory, lock file or missing receipt.
    pub(super) fn read(site: &Site, id: ContentDigest) -> Result<Option<Receipt>, String> {
        match Journal::observe(site, id)? {
            Some(journal) => journal.current(),
            None => Ok(None),
        }
    }

    /// Open an existing journal without its lock. Only for reading.
    pub(super) fn observe(site: &'a Site, id: ContentDigest) -> Result<Option<Self>, String> {
        let Some(root) = site.root()? else {
            return Ok(None);
        };
        if entry_type_at(root.as_fd(), Path::new(DIR))
            .map_err(|_| STORAGE)?
            .is_none()
        {
            return Ok(None);
        }
        let dir = open_dir_at(root.as_fd(), Path::new(DIR)).map_err(|_| STORAGE)?;
        private(&dir)?;
        Ok(Some(Self {
            site,
            root,
            dir,
            id,
        }))
    }

    /// The directory lock survives replacing the receipt file. Only called
    /// after all confirmations. No network service participates in locking.
    pub(super) fn lock(site: &'a Site, root: File, id: ContentDigest) -> Result<Self, String> {
        let path = Path::new(DIR);
        if mkdir_at(root.as_fd(), path, 0o700).map_err(|_| STORAGE)? {
            root.sync_all().map_err(|_| STORAGE)?;
        }
        let dir = open_dir_at(root.as_fd(), path).map_err(|_| STORAGE)?;
        private(&dir)?;
        dir.try_lock()
            .map_err(|_| "Ein anderer lokaler Einrichtungsschritt ist aktiv.")?;
        let journal = Self {
            site,
            root,
            dir,
            id,
        };
        journal.check()?;
        Ok(journal)
    }

    fn check(&self) -> Result<(), String> {
        self.site.fence(Identity::read(&self.root)?)?;
        private(&self.dir)?;
        if !same_file_at(self.root.as_fd(), Path::new(DIR), &self.dir).map_err(|_| STORAGE)? {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    /// Whether another descriptor holds the exclusive step lock right now.
    /// Never call this on the locked journal itself.
    pub(super) fn busy(&self) -> Result<bool, String> {
        match self.dir.try_lock_shared() {
            Ok(()) => {
                self.dir.unlock().map_err(|_| STORAGE)?;
                Ok(false)
            }
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(_)) => Err(STORAGE.into()),
        }
    }

    /// One bounded, private regular file directly inside the journal.
    pub(super) fn entry(&self, name: &str) -> Result<Option<Zeroizing<String>>, String> {
        self.check()?;
        let path = Path::new(name);
        if entry_type_at(self.dir.as_fd(), path)
            .map_err(|_| STORAGE)?
            .is_none()
        {
            return Ok(None);
        }
        let file = regular(&self.dir, path)?;
        ensure_private_regular(&file).map_err(|_| STORAGE)?;
        let bytes = read(&self.dir, name, LIMIT)?;
        if !same_file_at(self.dir.as_fd(), path, &file).map_err(|_| STORAGE)? {
            return Err(CHANGED.into());
        }
        Ok(Some(bytes))
    }

    /// Replace one entry atomically. The caller holds the lock and judges
    /// an uncertain durability itself.
    pub(super) fn replace(&self, name: &str, bytes: &[u8]) -> Result<AtomicWriteOutcome, String> {
        if bytes.len() as u64 > LIMIT {
            return Err(CHANGED.into());
        }
        write_atomic_at_checked(
            self.dir.as_fd(),
            OsStr::new(name),
            bytes,
            AtomicWriteOptions::private(),
            || {
                self.check()
                    .map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))
            },
        )
        .map_err(|_| STORAGE.into())
    }

    /// Only the phase of a stored receipt, also when an older release wrote
    /// it. This is no evidence for the current target.
    pub(super) fn phase(&self, id: ContentDigest) -> Result<Option<Phase>, String> {
        let Some(bytes) = self.entry(&id.to_string())? else {
            return Ok(None);
        };
        let receipt: Receipt = serde_json::from_str(&bytes).map_err(|_| STORAGE)?;
        if receipt.review.id()? != id {
            return Err(CHANGED.into());
        }
        Ok(Some(receipt.phase))
    }

    pub(super) fn current(&self) -> Result<Option<Receipt>, String> {
        let Some(bytes) = self.entry(&self.id.to_string())? else {
            return Ok(None);
        };
        let receipt: Receipt = serde_json::from_str(&bytes).map_err(|_| STORAGE)?;
        receipt.validate(self.site, &self.root, self.id)?;
        Ok(Some(receipt))
    }

    pub(super) fn save(&self, receipt: &Receipt) -> Result<(), String> {
        self.check()?;
        receipt.validate(self.site, &self.root, self.id)?;
        let bytes = serde_json::to_vec(receipt).map_err(|_| STORAGE)?;
        let prior = self.current()?;
        if prior
            .as_ref()
            .is_some_and(|r| r.phase != Phase::Admitted || r.proof != receipt.proof)
        {
            return Err(CHANGED.into());
        }
        if prior.is_none() {
            self.room()?;
        }
        match self.replace(&self.id.to_string(), &bytes)? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(
                "Beleg nicht sicher synchronisiert. Mit setup verify und ursprünglicher ID prüfen."
                    .into(),
            ),
        }
    }

    /// Whether the journal may take one more file.
    pub(super) fn room(&self) -> Result<(), String> {
        if read_dir_names(self.dir.as_fd()).map_err(|_| STORAGE)?.len() >= MAX_RECEIPTS {
            return Err(
                "Einrichtungsjournal voll. Alte abgeschlossene Belege lokal archivieren.".into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[test]
    fn only_a_satisfied_step_may_lack_its_device_proof() -> TestResult {
        let temp = tempfile::tempdir()?;
        crate::home::ensure_home(temp.path())?;
        let site = Site::open(temp.path())?;
        let root = site.require_root()?;
        let identity = Identity::read(&root)?;
        let proof = Some(ContentDigest::of(b"live device"));
        for (satisfied, proof, valid) in [
            (true, None, true),
            (true, proof, false),
            (false, proof, true),
            (false, None, false),
        ] {
            let review = Review {
                version: 1,
                nonce: ContentDigest::of(b"nonce"),
                issued: now(),
                scope: site.scope,
                goal: Goal::ProvisionAssistant,
                request: ContentDigest::of(b"request"),
                expected: None,
                root: Some(identity),
                before: ContentDigest::of(b"before"),
                after: None,
                satisfied,
                plan: None,
            };
            let id = review.id()?;
            let receipt = Receipt::new(review, identity, proof);
            assert_eq!(receipt.validate(&site, &root, id).is_ok(), valid);
        }
        Ok(())
    }
}
