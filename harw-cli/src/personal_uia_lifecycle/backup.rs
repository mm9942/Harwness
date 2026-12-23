//! Encrypted backup of one paused assistant. The preview only reads. The file
//! appears under its final name only after it was read back completely and the
//! assistant is still exactly the reviewed one.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, BufReader, BufWriter, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    EntryType, OpenMode, WalkLimits, entry_type_at, open_beneath, open_dir_at, read_dir_names,
    rename_noreplace_at, same_file_at, unlink_at, walk::walk_beneath_opened,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaState},
};
use harw_types::ContentDigest;
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    BackupArgs, ISOLATED, RESTORE_PENDING, TRANSCRIPTS, TransferLease,
    bundle::{
        self, EntryKind, EntryRow, FORMAT, GrantRow, MAX_DEPTH, MAX_ENTRIES, MAX_WHOLE, Manifest,
        Name, Place, Stamp, WorkRow, Writer, changed, classify, denied, stamp,
    },
    checkpoint, confirmation, hosted_here, project_memories,
    retirement::{self, guarded},
    stored,
};
use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::{
        self, WholeMemory,
        custody::{self, RecoveryKey},
    },
    personal_uia_provision::{INVALID_CONFIRMATION, STORE, open_private},
};

const NOT_PAUSED: &str = "Pausiere die Instanz auf diesem Host, bevor du sie sicherst.";
const UNSAFE: &str = "Der Zustand enthält einen Verweis, einen Mehrfachlink oder einen anderen unzulässigen Eintrag. Es wurde nichts gesichert.";
const NOT_WRITTEN: &str = "Die Sicherung konnte nicht geschrieben und geprüft werden.";

/// One file that the backup carries.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Listed {
    pub(super) path: String,
    pub(super) kind: EntryKind,
    pub(super) stamp: Stamp,
}

/// Everything below one instance directory that a backup knows about.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Listing {
    pub(super) files: Vec<Listed>,
    /// Categories and unknown names, sorted and without duplicates.
    pub(super) not_included: Vec<String>,
    /// Isolated projects whose memory or conversations stay behind.
    pub(super) project_memories: usize,
}

fn refused() -> HostError {
    denied(UNSAFE)
}

/// Whether the first assistant of the profile lives in this directory.
pub(super) fn legacy(target: &Target) -> bool {
    target.instance_dir() == target.remote_dir().join(STORE)
}

/// Open a carried file and require a single, own, regular one.
fn open_entry(instance: &File, path: &str) -> Result<File, HostError> {
    let file = open_beneath(instance.as_fd(), Path::new(path), OpenMode::read_only())?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != instance.metadata()?.uid() {
        return Err(refused());
    }
    Ok(file)
}

/// List what is there without reading any content.
pub(super) fn list(instance: &File, legacy: bool) -> Result<Listing, HostError> {
    let mut files = Vec::new();
    let mut not_included = BTreeSet::new();
    let mut add = |path: String| -> Result<(), HostError> {
        let kind = bundle::entry_kind(&path).ok_or_else(refused)?;
        if files.len() == MAX_ENTRIES {
            return Err(refused());
        }
        let stamp = stamp(&open_entry(instance, &path)?)?;
        files.push(Listed { path, kind, stamp });
        Ok(())
    };
    for name in read_dir_names(instance.as_fd())? {
        let name = name.into_string().map_err(|_| refused())?;
        let class = classify(&name, legacy);
        let tree = match class {
            // The number of project memories is taken below.
            Name::Skipped | Name::Memory | Name::Projects => continue,
            Name::LeftOut(category) => {
                not_included.insert(category.to_owned());
                continue;
            }
            Name::Unknown => {
                not_included.insert(name);
                continue;
            }
            Name::File(_) => false,
            Name::Tree | Name::Persona => {
                match entry_type_at(instance.as_fd(), Path::new(&name))? {
                    Some(EntryType::Dir) => true,
                    Some(EntryType::File) if class == Name::Persona => false,
                    _ => return Err(refused()),
                }
            }
        };
        if !tree {
            add(name)?;
            continue;
        }
        let directory = open_dir_at(instance.as_fd(), Path::new(&name))?;
        let mut walk = walk_beneath_opened(
            directory.as_fd(),
            WalkLimits {
                max_depth: MAX_DEPTH - 1,
                max_entries: MAX_ENTRIES,
                deadline: None,
            },
        )?;
        for entry in walk.by_ref() {
            let entry = entry?;
            let path = entry.rel_path.to_str().ok_or_else(refused)?;
            if name == TRANSCRIPTS && path.split('/').next() == Some(ISOLATED) {
                // Only the directory itself can be something else here.
                if path == ISOLATED && entry.entry_type != EntryType::Dir {
                    return Err(refused());
                }
                continue;
            }
            match entry.entry_type {
                EntryType::Dir => {}
                EntryType::File => {
                    let last = path.rsplit('/').next().unwrap_or(path);
                    if classify(last, false) != Name::Skipped {
                        add(format!("{name}/{path}"))?;
                    }
                }
                EntryType::Symlink | EntryType::Other => return Err(refused()),
            }
        }
        if walk.stopped().is_some() {
            return Err(refused());
        }
    }
    let project_memories = project_memories(instance).map_err(|_| refused())?;
    if project_memories > 0 {
        not_included.insert("project_memories".to_owned());
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Listing {
        files,
        not_included: not_included.into_iter().collect(),
        project_memories,
    })
}

/// A review with isolated projects also covers their number. Without one it
/// stays as it is.
fn with_projects(review: ContentDigest, projects: usize) -> Result<ContentDigest, HostError> {
    if projects == 0 {
        return Ok(review);
    }
    serde_json::to_vec(&(
        "harw.personal-uia.backup-review-projects/v1",
        review,
        projects,
    ))
    .map(|bytes| ContentDigest::of(&bytes))
    .map_err(|_| HostError::Revoked)
}

/// The state that one confirmation covers.
struct Review {
    listing: Listing,
    sidecars: Vec<(String, Vec<u8>)>,
    memory: Option<WholeMemory>,
    grants: Vec<GrantRow>,
    /// Highest revision of a device right that this host knows.
    grant_revision: Option<NonZeroU64>,
    /// None = not readable.
    open_work: Option<Vec<WorkRow>>,
    unreadable: Vec<&'static str>,
}

fn require_paused(target: &Target, record: &PersonalUiaRecord) -> Result<(), HostError> {
    if record.lifecycle.state != PersonalUiaState::Paused || !hosted_here(target.home(), record) {
        return Err(denied(NOT_PAUSED));
    }
    Ok(())
}

/// The caller holds the guards of a lifecycle change.
fn review(
    target: &Target,
    catalog: &PersonalUiaCatalog,
    record: &PersonalUiaRecord,
    transcript: ContentDigest,
) -> Result<Review, HostError> {
    require_paused(target, record)?;
    if catalog.restore_pending(&record.instance)? {
        return Err(HostError::Busy(RESTORE_PENDING.into()));
    }
    let instance = open_private(&target.instance_dir())?;
    let grants: Vec<_> = target
        .device_grants()?
        .into_iter()
        .map(|(device, grant)| GrantRow {
            device,
            revision: grant.revision,
            revoked: grant.revoked,
            expires_at: grant.expires_at,
            capabilities: grant.capabilities,
        })
        .collect();
    let base = catalog
        .floor(&record.instance)?
        .and_then(|floor| NonZeroU64::new(floor.grant_revision));
    let inventory = retirement::inventory(target, record, &Ok(transcript));
    Ok(Review {
        listing: list(&instance, legacy(target))?,
        sidecars: catalog.export_sidecars(record)?,
        memory: personal_uia_memory::whole_memory(&instance, record)?,
        grant_revision: grants.iter().map(|row| row.revision).chain(base).max(),
        grants,
        open_work: inventory.jobs.known().map(|items| {
            items
                .iter()
                .map(|item| WorkRow {
                    work: item.work.clone(),
                    kind: item.kind,
                    state: item.state,
                    attempt: item.attempt,
                })
                .collect()
        }),
        unreadable: inventory.unreadable(),
    })
}

impl Review {
    /// Commit to names, identities and extents, never to a content or key.
    fn digest(&self) -> Result<ContentDigest, HostError> {
        let files: Vec<_> = self
            .listing
            .files
            .iter()
            .map(|row| (&row.path, row.kind, row.stamp))
            .collect();
        let sidecars: Vec<_> = self
            .sidecars
            .iter()
            .map(|(kind, bytes)| (kind, ContentDigest::of(bytes)))
            .collect();
        let review = serde_json::to_vec(&(
            "harw.personal-uia.backup-review/v1",
            files,
            &self.listing.not_included,
            sidecars,
            self.memory.as_ref().map(|memory| memory.revision),
            &self.grants,
            self.grant_revision,
            &self.open_work,
        ))
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)?;
        with_projects(review, self.listing.project_memories)
    }

    fn bytes(&self) -> u64 {
        self.listing.files.iter().map(|row| row.stamp.2).sum()
    }

    fn describe(&self, value: &mut Value) {
        value["entries"] = json!(self.listing.files.len());
        value["entry_bytes"] = json!(self.bytes());
        value["memory_revision"] = json!(self.memory.as_ref().map(|memory| memory.revision));
        value["not_included"] = json!(self.listing.not_included);
        if self.listing.project_memories > 0 {
            value["project_memories"] = json!(self.listing.project_memories);
        }
        value["outside_the_backup"] = json!([
            "provider_credentials",
            "profile_job_store",
            "teams",
            "peers",
            "shared_memory_spaces",
            "device_local_memory",
            "defense",
        ]);
        value["open_work"] = json!(self.open_work);
        value["unknown_areas"] = json!(self.unreadable);
        value["rights_included"] = json!(false);
        value["credentials_included"] = json!(false);
    }
}

/// The unfinished file. It disappears with every error.
struct Unfinished<'a> {
    place: &'a Place,
    name: String,
    armed: bool,
}

impl<'a> Unfinished<'a> {
    fn create(place: &'a Place) -> Result<(Self, File), HostError> {
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|_| HostError::Storage(NOT_WRITTEN.into()))?;
        let name = format!(".harw-backup-{:016x}.tmp", u64::from_be_bytes(random));
        let file = open_beneath(
            place.directory.as_fd(),
            Path::new(&name),
            OpenMode::write_create_new(0o600),
        )?;
        Ok((
            Self {
                place,
                name,
                armed: true,
            },
            file,
        ))
    }

    fn publish(mut self) -> Result<(), HostError> {
        let directory = self.place.directory.as_fd();
        rename_noreplace_at(
            directory,
            Path::new(&self.name),
            directory,
            self.place.name(),
        )
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                bundle::taken()
            } else {
                error.into()
            }
        })?;
        self.armed = false;
        self.place.directory.sync_all()?;
        Ok(())
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if self.armed {
            // The first error counts, and the caller reports it.
            let _ = unlink_at(self.place.directory.as_fd(), Path::new(&self.name));
        }
    }
}

/// Copy one listed file. It must still be exactly the listed one.
fn copy_entry(
    writer: &mut Writer<'_, BufWriter<File>>,
    instance: &File,
    listed: &Listed,
    key: &RecoveryKey,
) -> Result<EntryRow, HostError> {
    let file = open_entry(instance, &listed.path)?;
    if stamp(&file)? != listed.stamp {
        return Err(changed());
    }
    let len = listed.stamp.2;
    let row = if listed.kind == EntryKind::Plain {
        writer.entry(&listed.path, listed.kind, &mut &file, len)?
    } else {
        let mut bytes = Vec::new();
        (&file).take(MAX_WHOLE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(changed());
        }
        let bytes = bundle::reseal(listed.kind, &listed.path, &bytes, &mut |purpose, value| {
            custody::export(instance, purpose, value, key)
        })?;
        writer.entry(
            &listed.path,
            listed.kind,
            &mut bytes.as_slice(),
            bytes.len() as u64,
        )?
    };
    if stamp(&file)? != listed.stamp {
        return Err(changed());
    }
    Ok(row)
}

fn write(
    output: File,
    instance: &File,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
    review: &Review,
    key: &RecoveryKey,
) -> Result<ContentDigest, HostError> {
    let now = Timestamp::now();
    let mut writer = Writer::new(BufWriter::new(output), key)?;
    let mut entries = Vec::with_capacity(review.listing.files.len());
    for listed in &review.listing.files {
        entries.push(copy_entry(&mut writer, instance, listed, key)?);
    }
    let mut sidecars = Vec::new();
    for (kind, bytes) in &review.sidecars {
        sidecars.push(writer.entry(
            kind,
            EntryKind::Sidecar,
            &mut bytes.as_slice(),
            bytes.len() as u64,
        )?);
    }
    let memory = match &review.memory {
        Some(reviewed) => {
            let (bytes, revision) =
                personal_uia_memory::export_whole_memory(instance, record, key, now)?
                    .filter(|(_, revision)| *revision == reviewed.revision)
                    .ok_or_else(changed)?;
            Some(writer.memory(revision, &bytes)?)
        }
        None => None,
    };
    let (output, digest) = writer.finish(&Manifest {
        format: FORMAT.into(),
        created_at: now,
        record: record.clone(),
        epoch,
        entries,
        sidecars,
        memory,
        grants: review.grants.clone(),
        grant_revision: review.grant_revision,
        open_work: review.open_work.clone(),
        forgotten: review
            .memory
            .as_ref()
            .map(|memory| memory.forgotten.clone())
            .unwrap_or_default(),
        not_included: review.listing.not_included.clone(),
    })?;
    output
        .into_inner()
        .map_err(|error| HostError::from(error.into_error()))?
        .sync_all()?;
    Ok(digest)
}

/// Preview a backup, or write exactly the confirmed one.
pub(super) fn run(
    target: &Target,
    args: &BackupArgs,
    confirm: Option<&str>,
    epoch: NonZeroU64,
    identity: Option<ContentDigest>,
) -> Result<Value, HostError> {
    require_paused(target, target.record())?;
    let place = Place::new(target.home(), &args.file)?;
    place.require_free()?;
    let (key, key_stamp) = place.recovery_key(target.home(), &args.key_file)?;
    // Hashing a large history must not hold the guards.
    let transcript = checkpoint(target)?;
    let look = |record: &PersonalUiaRecord, catalog: &PersonalUiaCatalog| {
        let review = review(target, catalog, record, transcript)?;
        let subject = (
            "backup",
            FORMAT,
            place.parent.to_str(),
            &place.name,
            key_stamp,
            transcript,
            review.digest()?,
        );
        let exact = confirmation(target, record, subject, epoch, identity)?;
        Ok::<_, HostError>((review, exact))
    };
    let (mut value, reviewed, exact) = guarded(target, epoch, identity, |catalog, record| {
        let (review, exact) = look(record, catalog)?;
        let mut value = stored(record, epoch, &catalog.work_intake(record));
        value["change"] = json!({"action": "backup"});
        review.describe(&mut value);
        Ok((value, review, exact))
    })?;
    match confirm {
        None => {
            value["state"] = json!("preview");
            value["confirmation"] = json!(exact);
            return Ok(value);
        }
        Some(token) if token == exact.to_string() => {}
        Some(_) => return Err(denied(INVALID_CONFIRMATION)),
    }

    // This can create the lock file, so it happens only after a confirmation
    // and never under the guards.
    let leases = TransferLease::acquire_all(&target.instance_dir(), target.record())?;
    guarded(target, epoch, identity, |catalog, record| {
        catalog.establish_floor(record, epoch)?;
        match &reviewed.memory {
            Some(memory) => catalog.record_forgotten(&record.instance, &memory.forgotten),
            None => Ok(()),
        }
    })?;
    let instance = open_private(&target.instance_dir())?;
    let (unfinished, output) = Unfinished::create(&place)?;
    let digest = write(output, &instance, target.record(), epoch, &reviewed, &key)?;
    let written = open_beneath(
        place.directory.as_fd(),
        Path::new(&unfinished.name),
        OpenMode::read_only(),
    )?;
    let checked = bundle::verify(&mut BufReader::new(&written), &key, &mut |_| Ok(()))?;
    if checked.digest != digest
        || !same_file_at(
            place.directory.as_fd(),
            Path::new(&unfinished.name),
            &written,
        )?
    {
        return Err(HostError::Storage(NOT_WRITTEN.into()));
    }
    guarded(target, epoch, identity, |catalog, record| {
        for lease in &leases {
            lease.validate()?;
        }
        // The same review again covers the record, all names and all stamps.
        if look(record, catalog)?.1 != exact {
            return Err(changed());
        }
        unfinished.publish()
    })?;
    value["state"] = json!("applied");
    value["bundle_digest"] = json!(digest);
    value["created_at"] = json!(checked.manifest.created_at);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt as _, symlink},
    };

    use super::super::bundle::tests::Vault;
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn private(path: &Path, bytes: &[u8]) -> io::Result<()> {
        fs::write(path, bytes)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[test]
    fn a_listing_names_what_stays_behind_and_skips_locks() -> TestResult {
        let vault = Vault::new()?;
        let root = vault.path("instance");
        for name in [
            "transcripts",
            "grants",
            ".uia-key-outreach",
            "memory-spaces-1",
            "jobs",
        ] {
            fs::create_dir(root.join(name))?;
        }
        for name in [
            "transcripts/a.jsonl",
            "transcripts/a.lease",
            "jobs/.x.tmp",
            "persona-policy.json",
            "outreach-v1.sealed",
            ".requested-reminders.lock",
            ".memory-floor-1",
            "future-store.v3",
        ] {
            private(&root.join(name), b"x")?;
        }
        let instance = open_private(&root)?;
        let listing = list(&instance, false)?;
        let paths: Vec<_> = listing.files.iter().map(|row| row.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "outreach-v1.sealed",
                "persona-policy.json",
                "transcripts/a.jsonl"
            ]
        );
        assert_eq!(
            listing.not_included,
            ["device_grants", "future-store.v3", "local_keys"]
        );
        assert!(list(&instance, false)? == listing);

        // The first assistant shares its directory with two foreign ones.
        fs::create_dir(root.join("catalog"))?;
        fs::create_dir(root.join("instances"))?;
        assert!(list(&instance, true)? == listing);
        assert!(list(&instance, false)? != listing);

        fs::write(root.join("transcripts/a.jsonl"), b"xy")?;
        assert!(list(&instance, true)? != listing);
        Ok(())
    }

    #[test]
    fn isolated_projects_stay_behind_and_only_their_number_is_named() -> TestResult {
        let vault = Vault::new()?;
        let root = vault.path("instance");
        fs::create_dir(root.join("transcripts"))?;
        private(&root.join("transcripts/a.jsonl"), b"x")?;
        let instance = open_private(&root)?;
        let plain = list(&instance, false)?;
        assert_eq!(plain.project_memories, 0);
        assert!(plain.not_included.is_empty());

        let (both, chats) = ("a1".repeat(32), "b2".repeat(32));
        let isolated = root.join("transcripts/.isolated");
        for path in [
            root.join("project-parts").join(&both),
            isolated.join(&both),
            isolated.join(&chats),
            isolated.join("routes"),
        ] {
            fs::create_dir_all(&path)?;
            private(&path.join("canary.jsonl"), b"x")?;
        }
        let listing = list(&instance, false)?;
        assert_eq!(listing.project_memories, 2);
        assert_eq!(listing.not_included, ["project_memories"]);
        assert!(listing.files == plain.files);

        let shown = |listing: &Listing| {
            let review = Review {
                listing: listing.clone(),
                sidecars: Vec::new(),
                memory: None,
                grants: Vec::new(),
                grant_revision: None,
                open_work: None,
                unreadable: Vec::new(),
            };
            let mut value = json!({});
            review.describe(&mut value);
            value
        };
        assert!(shown(&plain).get("project_memories").is_none());
        assert_eq!(shown(&listing)["project_memories"], json!(2));
        let review = ContentDigest::of(b"review");
        assert_eq!(with_projects(review, 0)?, review);
        assert_ne!(with_projects(review, 1)?, review);
        assert_ne!(with_projects(review, 1)?, with_projects(review, 2)?);

        // What is no part is unknown and refuses the backup.
        let wrong = root.join("project-parts/short");
        fs::create_dir(&wrong)?;
        assert!(list(&instance, false).is_err());
        fs::remove_dir(&wrong)?;
        list(&instance, false)?;
        let elsewhere = root.join("transcripts/moved");
        fs::rename(&isolated, &elsewhere)?;
        symlink(&elsewhere, &isolated)?;
        assert!(list(&instance, false).is_err());
        fs::remove_file(&isolated)?;
        private(&isolated, b"x")?;
        assert!(list(&instance, false).is_err());
        Ok(())
    }

    #[test]
    fn links_below_a_carried_name_refuse_the_backup() -> TestResult {
        let vault = Vault::new()?;
        let root = vault.path("instance");
        fs::create_dir(root.join("transcripts"))?;
        let instance = open_private(&root)?;
        let file = root.join("transcripts/a.jsonl");
        private(&file, b"x")?;
        list(&instance, false)?;

        let link = root.join("transcripts/b.jsonl");
        symlink(&file, &link)?;
        assert!(list(&instance, false).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(&file, &link)?;
        assert!(list(&instance, false).is_err());
        fs::remove_file(&link)?;
        list(&instance, false)?;
        symlink(root.join("transcripts"), root.join("jobs"))?;
        assert!(list(&instance, false).is_err());
        Ok(())
    }

    #[test]
    fn a_file_that_changed_after_the_review_is_not_carried() -> TestResult {
        let vault = Vault::new()?;
        let root = vault.path("instance");
        fs::create_dir(root.join("transcripts"))?;
        let file = root.join("transcripts/a.jsonl");
        private(&file, b"first")?;
        let instance = open_private(&root)?;
        let listing = list(&instance, false)?;
        let place = Place::new(&vault.path("home"), &vault.path("backups").join("one"))?;
        let (key, _) = place.recovery_key(&vault.path("home"), &vault.path("keys").join("key"))?;
        fs::write(&file, b"second")?;

        let (unfinished, output) = Unfinished::create(&place)?;
        let mut writer = Writer::new(BufWriter::new(output), &key)?;
        let listed = listing.files.first().ok_or("no entry")?;
        assert!(matches!(
            copy_entry(&mut writer, &instance, listed, &key),
            Err(HostError::Busy(_))
        ));
        drop(unfinished);
        assert_eq!(fs::read_dir(vault.path("backups"))?.count(), 0);
        Ok(())
    }

    #[test]
    fn publishing_never_replaces_a_file() -> TestResult {
        let vault = Vault::new()?;
        let path = vault.path("backups").join("one");
        let place = Place::new(&vault.path("home"), &path)?;
        let (unfinished, _output) = Unfinished::create(&place)?;
        private(&path, b"mine")?;
        assert!(unfinished.publish().is_err());
        assert_eq!(fs::read(&path)?, b"mine");
        assert_eq!(fs::read_dir(vault.path("backups"))?.count(), 1);
        fs::remove_file(&path)?;
        let (unfinished, _output) = Unfinished::create(&place)?;
        unfinished.publish()?;
        assert_eq!(fs::read(&path)?, b"");
        Ok(())
    }
}
