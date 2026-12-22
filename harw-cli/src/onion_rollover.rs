//! Private CLI composition of the independently pinned locator signer and
//! one deployment's durable client service generation.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::{fd::AsFd, unix::fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{KeyPair, ML_DSA_87, ML_DSA_87_SIGNING, ParsedPublicKey, PqdsaKeyPair};
use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_node_listener::rollover::RolloverStageObservation;
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    OnionCandidatePublisher, OnionLocator, OnionPlane, OnionPublication, OnionPublisherStatus,
};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    DecisionKind, Digest, MAX_OFFER_LIFETIME_MS, ML_DSA_87_SIGNATURE_BYTES, RolloverPlane,
    RouteDecision, RouteOffer, RouteScope, RouteVersion, SignedDecision, SignedOffer, VERSION,
    digest,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub(crate) mod authority;
pub(crate) mod backup;
#[cfg(feature = "onion-internal-probe")]
pub(crate) mod internal;
pub(crate) mod operator;
mod reachability;
pub(crate) mod recipients;
mod recovery_export;
mod retention;
mod runtime;
mod store;
#[cfg(test)]
pub(crate) use runtime::signed_routes::{SignedRoutes, SupervisedRoutes};
pub(crate) use runtime::{ConfiguredRollover, RunningRollover};
use store::Journal;

const KEY_FILE: &str = "locator-authority.pk8";
const AUTHORITY_KEY_BYTES: usize = 2592;
const MAX_PRIVATE_KEY_BYTES: u64 = 8192;
const STAGE_FRESHNESS_MS: u64 = 120_000;

type Result<T> = std::result::Result<T, &'static str>;

// After the durable commit, the supervisor alone retries the signed locator.
// Its controller must await promotion while the supervisor can still recover.
async fn promote_committed_publisher(publisher: &OnionCandidatePublisher) -> Result<()> {
    let mut status = publisher.status();
    loop {
        let publication = {
            let state = status
                .wait_for(|state| match state {
                    OnionPublisherStatus::Published(publication) => publication.is_live(),
                    OnionPublisherStatus::Failed(_) | OnionPublisherStatus::Stopped => true,
                    _ => false,
                })
                .await
                .map_err(|_| "committed publisher is unavailable")?;
            match &*state {
                OnionPublisherStatus::Published(publication) => publication.clone(),
                _ => return Err("committed publisher is unavailable"),
            }
        };
        // Release the watch borrow above before the manager takes its own
        // snapshot across promotion. A retiring launch may still report live.
        if publisher
            .promote_if_current(&publication)
            .map_err(|_| "could not promote the committed publisher")?
        {
            return Ok(());
        }
        status
            .changed()
            .await
            .map_err(|_| "committed publisher is unavailable")?;
    }
}

/// Read-only custody of one explicit dedicated role. There is no generic
/// sign operation, credential generation, key export, or KMS access here.
pub(crate) struct LocatorSigner {
    scope: RouteScope,
    key: PqdsaKeyPair,
    verifier: ParsedPublicKey,
    public_key: Vec<u8>,
    directory: PrivateDirectory,
    custody: File,
    changed_at: (i64, i64),
}

impl LocatorSigner {
    pub(crate) fn open(directory: &Path, scope: RouteScope, public_key: Vec<u8>) -> Result<Self> {
        Self::open_scoped(
            directory,
            scope,
            public_key,
            RolloverPlane::Client,
            CLIENT_ONION_SERVICE,
        )
    }

    fn open_scoped(
        directory: &Path,
        scope: RouteScope,
        public_key: Vec<u8>,
        plane: RolloverPlane,
        service: &str,
    ) -> Result<Self> {
        scope
            .commitment()
            .map_err(|_| "invalid locator authority scope")?;
        if scope.plane != plane
            || scope.service != service
            || public_key.len() != AUTHORITY_KEY_BYTES
        {
            return Err("invalid locator authority pin");
        }
        let directory = PrivateDirectory::open(directory)?;
        authority::require_role(&directory, &scope, &public_key)?;
        let (key, custody, after) = Self::read_key(&directory)?;
        if key.public_key().as_ref() != public_key.as_slice() {
            return Err("locator authority key differs from the independent pin");
        }
        let verifier = ParsedPublicKey::new(&ML_DSA_87, &public_key)
            .map_err(|_| "invalid locator authority public pin")?;
        Ok(Self {
            scope,
            key,
            verifier,
            public_key,
            directory,
            custody,
            changed_at: (after.ctime(), after.ctime_nsec()),
        })
    }

    fn read_key(directory: &PrivateDirectory) -> Result<(PqdsaKeyPair, File, std::fs::Metadata)> {
        let key = directory
            .file(KEY_FILE)?
            .ok_or("locator authority key is absent")?;
        let before = key
            .metadata()
            .map_err(|_| "locator authority key is unavailable")?;
        if before.len() == 0 || before.len() > MAX_PRIVATE_KEY_BYTES {
            return Err("locator authority key size is invalid");
        }
        let length =
            usize::try_from(before.len()).map_err(|_| "locator authority key size is invalid")?;
        let mut bytes = Zeroizing::new(vec![0; length]);
        let mut reader = &key;
        reader
            .read_exact(bytes.as_mut_slice())
            .map_err(|_| "locator authority key is unavailable")?;
        let mut trailing = Zeroizing::new([0_u8]);
        let trailing = reader
            .read(&mut trailing[..])
            .map_err(|_| "locator authority key is unavailable")?;
        let after = key
            .metadata()
            .map_err(|_| "locator authority key is unavailable")?;
        if trailing != 0
            || (before.ctime(), before.ctime_nsec(), before.nlink())
                != (after.ctime(), after.ctime_nsec(), after.nlink())
            || !directory.same_file(KEY_FILE, &key)?
        {
            return Err("locator authority key changed while reading");
        }
        let custody = key;
        let key = PqdsaKeyPair::from_pkcs8(&ML_DSA_87_SIGNING, &bytes)
            .map_err(|_| "invalid ML-DSA-87 locator authority key")?;
        Ok((key, custody, after))
    }

    fn require_custody(&self) -> Result<()> {
        self.directory.still_owned()?;
        authority::require_role(&self.directory, &self.scope, &self.public_key)?;
        self.directory.require_file(&self.custody)?;
        let meta = self
            .custody
            .metadata()
            .map_err(|_| "locator authority key unavailable")?;
        if self.changed_at != (meta.ctime(), meta.ctime_nsec())
            || !self.directory.same_file(KEY_FILE, &self.custody)?
        {
            return Err("locator authority was replaced");
        }
        Ok(())
    }

    pub(crate) fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    fn offer(&self, offer: RouteOffer) -> Result<SignedOffer> {
        if offer.scope != self.scope {
            return Err("locator offer differs from the provisioned authority scope");
        }
        let signature = self.sign(&offer.transcript().map_err(|_| "invalid locator offer")?)?;
        Ok(SignedOffer { offer, signature })
    }

    fn decision(&self, pending: &SignedOffer, decision: RouteDecision) -> Result<SignedDecision> {
        self.verify_offer(pending)?;
        if decision.offer_digest
            != pending
                .offer
                .commitment()
                .map_err(|_| "invalid locator offer")?
            || decision.rotation_id != pending.offer.rotation_id
            || decision.candidate_generation != pending.offer.candidate.generation
        {
            return Err("locator decision differs from the exact reservation");
        }
        let signature = self.sign(
            &decision
                .transcript()
                .map_err(|_| "invalid locator decision")?,
        )?;
        Ok(SignedDecision {
            decision,
            signature,
        })
    }

    fn sign(&self, bound_transcript: &[u8]) -> Result<Vec<u8>> {
        self.require_custody()?;
        let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
        let size = self
            .key
            .sign(bound_transcript, &mut signature)
            .map_err(|_| "locator authority signing failed")?;
        if size != signature.len() {
            return Err("locator authority signature size changed");
        }
        self.verify(bound_transcript, &signature)?;
        Ok(signature)
    }

    fn verify_offer(&self, signed: &SignedOffer) -> Result<()> {
        if signed.offer.scope != self.scope {
            return Err("locator offer differs from the provisioned authority scope");
        }
        let transcript = signed
            .offer
            .transcript()
            .map_err(|_| "invalid locator offer")?;
        self.verify(&transcript, &signed.signature)
    }

    fn verify(&self, transcript: &[u8], signature: &[u8]) -> Result<()> {
        if signature.len() != ML_DSA_87_SIGNATURE_BYTES {
            return Err("invalid locator signature size");
        }
        self.verifier
            .verify_sig(transcript, signature)
            .map_err(|_| "locator authority signature is invalid")
    }
}

pub(crate) struct PrivateDirectory {
    path: PathBuf,
    pub(crate) dir: File,
}

impl PrivateDirectory {
    fn duplicate(&self) -> Result<Self> {
        self.still_owned()?;
        Ok(Self {
            path: self.path.clone(),
            dir: self
                .dir
                .try_clone()
                .map_err(|_| "private directory unavailable")?,
        })
    }

    pub(crate) fn open(path: &Path) -> Result<Self> {
        if !path.is_absolute()
            || path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Err("rollover directory must be absolute");
        }
        let root_path = Path::new("/");
        let root = File::from(
            open_dir_nofollow(root_path).map_err(|_| "rollover directory is unavailable")?,
        );
        let relative = path
            .strip_prefix(root_path)
            .map_err(|_| "rollover directory is unavailable")?;
        let dir = open_beneath(root.as_fd(), relative, OpenMode::read_only())
            .map_err(|_| "rollover directory is unavailable")?;
        ensure_owned_directory(&dir).map_err(|_| "rollover directory is not privately owned")?;
        if dir
            .metadata()
            .map_err(|_| "rollover directory is unavailable")?
            .mode()
            & 0o077
            != 0
        {
            return Err("rollover directory is not private");
        }
        Ok(Self {
            path: path.into(),
            dir,
        })
    }

    pub(crate) fn file(&self, name: &str) -> Result<Option<File>> {
        match open_beneath(self.dir.as_fd(), Path::new(name), OpenMode::read_only()) {
            Ok(file) => {
                self.require_file(&file)?;
                Ok(Some(file))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err("rollover file could not be opened safely"),
        }
    }

    pub(crate) fn require_file(&self, file: &File) -> Result<()> {
        ensure_private_regular(file).map_err(|_| "rollover file is not a private regular file")?;
        if file
            .metadata()
            .map_err(|_| "rollover file is unavailable")?
            .nlink()
            != 1
        {
            return Err("rollover file has multiple filesystem links");
        }
        Ok(())
    }

    pub(crate) fn same_file(&self, name: &str, file: &File) -> Result<bool> {
        harw_fsutil::same_file_at(self.dir.as_fd(), Path::new(name), file)
            .map_err(|_| "rollover file identity is unavailable")
    }

    pub(crate) fn still_owned(&self) -> Result<()> {
        let current = Self::open(&self.path)?;
        let current = current
            .dir
            .metadata()
            .map_err(|_| "rollover directory is unavailable")?;
        let original = self
            .dir
            .metadata()
            .map_err(|_| "rollover directory is unavailable")?;
        if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
            return Err("rollover directory changed");
        }
        Ok(())
    }
}

fn now_ms() -> Result<u64> {
    let delta = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "rollover clock is unavailable")?;
    u64::try_from(delta.as_millis()).map_err(|_| "rollover clock is out of range")
}

fn opaque(value: impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(&value).map_err(|_| "rollover report is unavailable")?;
    Ok(blake3::Hash::from_bytes(digest(&bytes))
        .to_hex()
        .to_string())
}

/// Name of one required recipient in local reports. It reveals neither the
/// device nor its key.
fn recipient_label(scope: &RouteScope) -> Result<String> {
    let commitment = scope
        .commitment()
        .map_err(|_| "invalid rollover recipient scope")?;
    let mut label = opaque(("harw.rollover.recipient-label/v1", commitment))?;
    label.truncate(16);
    Ok(label)
}

/// Exact ordered membership, primary first. Independent of any state.
fn roster_digest<'a>(scopes: impl IntoIterator<Item = &'a RouteScope>) -> Result<String> {
    let commitments = scopes
        .into_iter()
        .map(|scope| {
            scope
                .commitment()
                .map_err(|_| "invalid rollover recipient scope")
        })
        .collect::<Result<Vec<_>>>()?;
    opaque(("harw.rollover.roster/v1", commitments))
}

fn locator(version: &RouteVersion) -> Result<OnionLocator> {
    let value: OnionLocator = version
        .locator
        .parse()
        .map_err(|_| "invalid rollover locator")?;
    if version.generation == 0 || value.to_string() != version.locator {
        return Err("noncanonical rollover locator");
    }
    Ok(value)
}

fn matches_publication(
    scope: &RouteScope,
    version: &RouteVersion,
    publication: &OnionPublication,
) -> bool {
    let plane = match scope.plane {
        RolloverPlane::Client => OnionPlane::Client,
        RolloverPlane::Internal => OnionPlane::Internal,
    };
    publication.is_live()
        && publication.plane() == plane
        && publication.service_id().as_str() == scope.service
        && publication.locator_generation().get() == version.generation
        && locator(version).is_ok_and(|locator| &locator == publication.locator())
}
