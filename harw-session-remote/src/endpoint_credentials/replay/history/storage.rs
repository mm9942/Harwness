//! Encrypted history beside the enrollment and an independent retained
//! minimum outside its directory. No path is taken from a credential.

use super::*;

struct Layout {
    slot: ContentDigest,
    archive: PathBuf,
    floor: PathBuf,
}

impl Layout {
    fn new(config: &Path, role: ChildInfoJournal) -> Result<Self, Error> {
        // Equivalent spellings must select the very same withdrawal history.
        // Preserve ".." during this pass so the canonical parent check below
        // continues to refuse ancestor traversal and links.
        let config: PathBuf = config.components().collect();
        let parent = config.parent().ok_or(Error::Storage)?;
        let independent = parent.parent().ok_or(Error::Storage)?;
        if !config.is_absolute()
            || config.file_name().is_none()
            || parent.canonicalize().map_err(|_| Error::Storage)? != parent
        {
            return Err(Error::NotAdmitted);
        }
        let root = File::from(open_dir_nofollow(parent).map_err(|_| Error::Storage)?);
        check_dir(&root)?;
        let outer = File::from(open_dir_nofollow(independent).map_err(|_| Error::Storage)?);
        ensure_owned_directory(&outer).map_err(|_| Error::Storage)?;
        if outer.metadata().map_err(|_| Error::Storage)?.mode() & 0o022 != 0 {
            return Err(Error::Storage);
        }
        let purpose = if role == ChildInfoJournal::Sender {
            "sender"
        } else {
            "recipient"
        };
        let slot = ContentDigest::of(
            &[
                b"harw.sealed-endpoint-approval/v1\0".as_slice(),
                purpose.as_bytes(),
                config.as_os_str().as_encoded_bytes(),
            ]
            .concat(),
        );
        let archive = parent.join(format!(".child-info-history-{slot}"));
        let floor = independent.join(format!(".child-info-floor-{slot}"));
        Ok(Self {
            slot,
            archive,
            floor,
        })
    }

    fn empty(&self) -> History {
        History {
            slot: self.slot,
            rows: Vec::new(),
        }
    }

    fn absent(&self) -> bool {
        [
            &self.archive,
            &self.floor,
            &custody::key_path(&self.archive),
            &custody::key_path(&self.floor),
        ]
        .iter()
        .all(|dir| {
            dir.symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
    }

    fn interrupted_genesis(&self) -> bool {
        let check = || -> Result<bool, Error> {
            let floor = PrivateDirectory::open(&self.floor)?.protected(
                JournalRole::EnrollmentFloor,
                self.slot,
                false,
            )?;
            let _guard = floor.lock()?;
            let head = encode(&self.empty().head()?)?;
            Ok(floor.read(INTENT, MAX_HEAD)? == head
                && floor
                    .read_optional(HEAD, MAX_HEAD)?
                    .is_none_or(|value| value == head))
        };
        check().unwrap_or(false)
    }

    fn initial(&self) -> Result<Store, Error> {
        let empty = self.empty();
        let initial = encode(&empty)?;
        let head = encode(&empty.head()?)?;
        let (archive, floor) = initialize_unpublished_pair(
            &self.archive,
            &self.floor,
            self.slot,
            JournalRole::Enrollment,
            INTENT,
            GenesisRecord {
                name: ARCHIVE,
                bytes: &initial,
                limit: MAX_ARCHIVE,
            },
            GenesisRecord {
                name: HEAD,
                bytes: &head,
                limit: MAX_HEAD,
            },
        )?;
        Ok(Store { archive, floor })
    }

    fn open(&self) -> Result<Store, Error> {
        let archive = PrivateDirectory::open(&self.archive)?.protected(
            JournalRole::Enrollment,
            self.slot,
            false,
        )?;
        let floor = PrivateDirectory::open(&self.floor)?.protected(
            JournalRole::EnrollmentFloor,
            self.slot,
            false,
        )?;
        archive.require_distinct(&floor)?;
        Ok(Store { archive, floor })
    }
}

struct Store {
    archive: PrivateDirectory,
    floor: PrivateDirectory,
}

impl Store {
    fn load(&self, slot: ContentDigest) -> Result<(History, Option<Event>), Error> {
        if self.floor.read_optional(INTENT, MAX_HEAD)?.is_some() {
            return Err(Error::Uncertain);
        }
        let retained: Head = serde_json::from_slice(&self.floor.read(HEAD, MAX_HEAD)?)
            .map_err(|_| Error::Storage)?;
        let mut history: History =
            serde_json::from_slice(&self.archive.read(ARCHIVE, MAX_ARCHIVE)?)
                .map_err(|_| Error::Storage)?;
        if history.slot != slot || history.rows.len() > RETAIN || retained.slot != slot {
            return Err(Error::Conflict);
        }
        if history.head()? == retained {
            return Ok((history, None));
        }
        // An interrupted write may have persisted exactly one successor.
        // Never roll it back or silently adopt it on a live mount.
        let pending = history.rows.pop().ok_or(Error::Conflict)?;
        if history.head()? != retained {
            return Err(Error::Conflict);
        }
        Ok((history, Some(pending)))
    }

    fn publish(&self, history: History, current: impl Fn() -> bool) -> Result<(), Error> {
        if !current() {
            return Err(Error::NotAdmitted);
        }
        let head = history.head()?;
        self.archive
            .write(ARCHIVE, &encode(&history)?, MAX_ARCHIVE)?;
        if !current() {
            return Err(Error::Uncertain);
        }
        self.floor
            .write(HEAD, &encode(&head)?, MAX_HEAD)
            .map_err(|_| Error::Uncertain)?;
        let (actual, pending) = self.load(head.slot)?;
        if pending.is_some() || actual.head()? != head || !current() {
            return Err(Error::Uncertain);
        }
        Ok(())
    }
}

struct Pin {
    file: File,
    revision: (u64, i64, i64),
}

impl Pin {
    fn capture(files: &PrivateDirectory, name: &str) -> Result<Self, Error> {
        let file = open_beneath(files.dir.as_fd(), Path::new(name), OpenMode::read_only())
            .map_err(|_| Error::Storage)?;
        check_file(&file)?;
        let stat = file.metadata().map_err(|_| Error::Storage)?;
        Ok(Self {
            file,
            revision: (stat.len(), stat.ctime(), stat.ctime_nsec()),
        })
    }

    fn current(&self, files: &PrivateDirectory, name: &str) -> bool {
        files.check_location().is_ok()
            && same_file_at(files.dir.as_fd(), Path::new(name), &self.file).unwrap_or(false)
            && self.file.metadata().is_ok_and(|stat| {
                stat.nlink() == 1 && (stat.len(), stat.ctime(), stat.ctime_nsec()) == self.revision
            })
    }
}

/// A change to either the archive or independent head invalidates every
/// existing sender, receiver and receipt handler holding this snapshot.
pub struct EndpointApprovalPin {
    store: Store,
    archive: Pin,
    floor: Pin,
    start: u64,
    deadline: u64,
}

impl EndpointApprovalPin {
    #[must_use]
    pub fn current(&self) -> bool {
        clock().is_ok_and(|now| self.start <= now && now < self.deadline)
            && self.archive.current(&self.store.archive, ARCHIVE)
            && self.floor.current(&self.store.floor, HEAD)
    }
}

fn request(
    history: &History,
    candidate: Option<&EndpointApproval>,
    pending: Option<&Event>,
) -> Result<(EndpointApprovalReview, Event), Error> {
    let next = history.transition(candidate)?;
    if pending.is_some_and(|p| !p.same(&next)) || !next.revoked && !next.pair.current(clock()?) {
        return Err(Error::NotAdmitted);
    }
    let prior = history.rows.last();
    let changed = !prior.is_some_and(|row| row.same(&next));
    let approval = ContentDigest::of(&encode(&(
        "harw.approve-sealed-endpoints/v1",
        history.head()?,
        &next,
    ))?);
    Ok((
        EndpointApprovalReview {
            approval,
            revision: history.rows.len() + usize::from(changed),
            prior_issuer: prior.map(|row| row.pair.issuer),
            issuer: next.pair.issuer,
            issuer_version: next.pair.issuer_version,
            sender: next.pair.sender.credential,
            recipient: next.pair.recipient.credential,
            context: next.pair.context,
            storage: next.pair.storage,
            owner_epoch: next.pair.owner_epoch,
            grant_revision: next.pair.grant,
            policy_revision: next.pair.policy,
            valid_until_ms: next.pair.not_after_ms,
            revoked: next.revoked,
            changed,
        },
        next,
    ))
}

impl ChildInfoJournal {
    /// Review or authorize a currently verified pair. None withdraws only the
    /// active pair, including when its old credential files are gone.
    pub fn approve_endpoints(
        self,
        config: &Path,
        candidate: Option<&EndpointApproval>,
        approval: Option<ContentDigest>,
        current: impl Fn() -> bool,
    ) -> Result<EndpointApprovalReview, Error> {
        let layout = Layout::new(config, self)?;
        if !current() {
            return Err(Error::NotAdmitted);
        }
        let store = if layout.absent() {
            let (preview, _) = request(&layout.empty(), candidate, None)?;
            let Some(token) = approval else {
                return Ok(preview);
            };
            if token != preview.approval {
                return Err(Error::Conflict);
            }
            layout.initial()?
        } else {
            // Resume only a previously approved first installation with its
            // exact retained initialization intent. Losing a floor never
            // creates a new permission.
            match layout.open() {
                Ok(opened) if opened.floor.read_optional(INTENT, MAX_HEAD)?.is_none() => opened,
                _ if candidate.is_some() && layout.interrupted_genesis() => {
                    let (preview, _) = request(&layout.empty(), candidate, None)?;
                    if approval.is_none() {
                        return Ok(preview);
                    }
                    if approval != Some(preview.approval) {
                        return Err(Error::Conflict);
                    }
                    layout.initial()?
                }
                _ => return Err(Error::Storage),
            }
        };
        let _floor = store.floor.lock()?;
        let _archive = store.archive.lock()?;
        let (mut history, pending) = store.load(layout.slot)?;
        let (review, mut next) = request(&history, candidate, pending.as_ref())?;
        if let Some(token) = approval {
            if review.approval != token || !current() {
                return Err(Error::Conflict);
            }
            if review.changed {
                let replaces = self == Self::Recipient
                    && !next.revoked
                    && history.rows.last().is_some_and(|prior| {
                        !prior.revoked && next.pair.replaces_recipient_key(&prior.pair)
                    });
                if replaces {
                    // A resumed write keeps its first time. A later one would
                    // admit more.
                    let first = pending.as_ref().and_then(|row| row.replaced_at_ms);
                    next.replaced_at_ms = Some(match first {
                        Some(time) => time,
                        None => NonZeroU64::new(clock()?).ok_or(Error::NotAdmitted)?,
                    });
                }
                history.rows.push(next);
                store.publish(history, || {
                    current()
                        && (review.revoked || clock().is_ok_and(|now| now < review.valid_until_ms))
                })?;
            }
        }
        Ok(review)
    }

    /// Check a reusable endpoint pair against both retained roots before
    /// registration. No adoption, issuance or rollover occurs on this path.
    pub fn pin_endpoints(
        self,
        config: &Path,
        verified: &EndpointApproval,
    ) -> Result<EndpointApprovalPin, Error> {
        let (pin, ()) = self.pin_rows(config, |rows| {
            let current = rows.last().ok_or(Error::NotAdmitted)?;
            if current.revoked || current.pair != verified.0 {
                return Err(Error::NotAdmitted);
            }
            Ok((current.pair.not_before_ms, current.pair.not_after_ms, ()))
        })?;
        Ok(pin)
    }

    /// Pin the current pair together with the exact one whose recipient key it
    /// replaced, and return the retained time of that replacement.
    pub fn pin_replaced(
        self,
        config: &Path,
        current: &EndpointApproval,
        previous: &EndpointApproval,
    ) -> Result<(EndpointApprovalPin, NonZeroU64), Error> {
        if self != Self::Recipient {
            return Err(Error::NotAdmitted);
        }
        self.pin_rows(config, |rows| {
            let [.., prior, active] = rows else {
                return Err(Error::NotAdmitted);
            };
            if active.revoked
                || prior.revoked
                || active.pair != current.0
                || prior.pair != previous.0
                || !active.pair.replaces_recipient_key(&prior.pair)
            {
                return Err(Error::NotAdmitted);
            }
            let replaced_at = active.replaced_at_ms.ok_or(Error::NotAdmitted)?;
            Ok((
                active.pair.not_before_ms,
                active.pair.not_after_ms,
                replaced_at,
            ))
        })
    }

    /// `admit` checks the committed rows and names the start and the deadline
    /// of the pin.
    fn pin_rows<T>(
        self,
        config: &Path,
        admit: impl FnOnce(&[Event]) -> Result<(u64, u64, T), Error>,
    ) -> Result<(EndpointApprovalPin, T), Error> {
        let layout = Layout::new(config, self)?;
        let store = layout.open()?;
        let _floor = store.floor.lock()?;
        let _archive = store.archive.lock()?;
        let archive = Pin::capture(&store.archive, ARCHIVE)?;
        let floor = Pin::capture(&store.floor, HEAD)?;
        let (history, pending) = store.load(layout.slot)?;
        if pending.is_some() {
            return Err(Error::NotAdmitted);
        }
        let (start, deadline, admitted) = admit(&history.rows)?;
        let pin = EndpointApprovalPin {
            store,
            archive,
            floor,
            start,
            deadline,
        };
        if !pin.current() {
            return Err(Error::NotAdmitted);
        }
        Ok((pin, admitted))
    }
}
