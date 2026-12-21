//! Small owner-only intent and evidence journal for the time before there
//! is a runtime. One lock, one canonical receipt per exact approved step.
//! No request arguments, provider URLs, credentials or diagnostic strings.

use std::{ffi::OsStr, fs::File, io, os::fd::AsFd as _, path::Path};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, atomic::write_atomic_at_checked,
    ensure_private_regular, entry_type_at, mkdir_at, open_dir_at, read_dir_names, same_file_at,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    bootstrap::Image,
    flow::{Evidence, Goal, Review, now},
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
        use Evidence::*;
        use Goal::*;
        match self.phase {
            Phase::Admitted => self.evidence == Uncertain,
            Phase::Verified => matches!(
                (self.review.goal, self.evidence),
                (Bootstrap, BootstrapReady)
                    | (ProtectHome, HomePrivate)
                    | (SelectModel, ProfileModelSelected)
                    | (SelectUia, ProfileUiaSelected)
                    | (RestoreSelection, SelectionRestored)
                    | (CheckProvider, ModelListed)
                    | (CheckGateway, LocalSessionHello)
                    | (CheckDevice, DeviceAuthorized)
                    | (Handoff, SetupNoteSaved)
            ),
            Phase::Blocked => matches!(
                (self.review.goal, self.evidence),
                (
                    CheckProvider,
                    ModelMissing | CatalogIncomplete | CredentialUnavailable | CredentialRejected
                ) | (
                    CheckProvider | CheckGateway,
                    EndpointUnavailable | InvalidResponse
                )
            ),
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
            || self.proof.is_some() != matches!(self.review.goal, Goal::CheckDevice | Goal::Handoff)
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

pub(super) struct Journal<'a> {
    site: &'a Site,
    id: ContentDigest,
    pub(super) root: File,
    pub(super) dir: File,
}

impl<'a> Journal<'a> {
    /// Lookup never creates a directory, lock file or missing receipt.
    pub(super) fn read(site: &Site, id: ContentDigest) -> Result<Option<Receipt>, String> {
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
        let journal = Journal {
            site,
            root,
            dir,
            id,
        };
        journal.current()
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

    pub(super) fn current(&self) -> Result<Option<Receipt>, String> {
        self.check()?;
        let name = self.id.to_string();
        let path = Path::new(&name);
        if entry_type_at(self.dir.as_fd(), path)
            .map_err(|_| STORAGE)?
            .is_none()
        {
            return Ok(None);
        }
        let file = regular(&self.dir, path)?;
        ensure_private_regular(&file).map_err(|_| STORAGE)?;
        let bytes = read(&self.dir, &name, LIMIT)?;
        let receipt: Receipt = serde_json::from_str(&bytes).map_err(|_| STORAGE)?;
        if !same_file_at(self.dir.as_fd(), path, &file).map_err(|_| STORAGE)? {
            return Err(CHANGED.into());
        }
        receipt.validate(self.site, &self.root, self.id)?;
        Ok(Some(receipt))
    }

    pub(super) fn save(&self, receipt: &Receipt) -> Result<(), String> {
        self.check()?;
        receipt.validate(self.site, &self.root, self.id)?;
        let bytes = serde_json::to_vec(receipt).map_err(|_| STORAGE)?;
        let prior = self.current()?;
        if bytes.len() as u64 > LIMIT
            || prior
                .as_ref()
                .is_some_and(|r| r.phase != Phase::Admitted || r.proof != receipt.proof)
        {
            return Err(CHANGED.into());
        }
        if prior.is_none()
            && read_dir_names(self.dir.as_fd()).map_err(|_| STORAGE)?.len() >= MAX_RECEIPTS
        {
            return Err(
                "Einrichtungsjournal voll. Alte abgeschlossene Belege lokal archivieren.".into(),
            );
        }
        let name = self.id.to_string();
        let outcome = write_atomic_at_checked(
            self.dir.as_fd(),
            OsStr::new(&name),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                self.check()
                    .map_err(|_| io::Error::from(io::ErrorKind::PermissionDenied))
            },
        )
        .map_err(|_| STORAGE)?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(
                "Beleg nicht sicher synchronisiert. Mit setup verify und ursprünglicher ID prüfen."
                    .into(),
            ),
        }
    }
}
