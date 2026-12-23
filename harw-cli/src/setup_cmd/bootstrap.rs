//! Build the ordinary Harwness scaffold in an isolated private staging
//! directory. Publish each known top-level entry exactly once with no
//! replacement. A crash on either side of rename is reconciled from both
//! directories against the original manifest. Never run bundle updates over
//! a populated home during recovery.

use std::{
    fs::File,
    io::Read as _,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    time::{Duration, Instant},
};

use harw_fsutil::{
    EntryType, OpenMode, WalkLimits, ensure_owned_directory, ensure_private_regular, entry_type_at,
    mkdir_at, open_beneath, open_dir_at, read_dir_names, same_file_at, walk_beneath_fd,
};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::json;
use zeroize::Zeroizing;

use super::{
    flow::{Change, Review, live},
    journal::{DIR, Journal, Receipt},
    local::{CHANGED, INVALID, Identity, STORAGE, Site, digest, private, read, regular},
};

/// Publish the profile pointer last. Journal content cannot supply a path.
const PARTS: &[&str] = &[
    "cache",
    "agents",
    "skills",
    ".bundle-manifest.toml",
    "auth.toml",
    "installation_id",
    "config.toml",
    "profiles",
    "active_profile",
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    name: ContentDigest,
    root: Identity,
    parts: Vec<ContentDigest>,
}

fn empty(root: &File) -> Result<bool, String> {
    Ok(read_dir_names(root.as_fd())
        .map_err(|_| STORAGE)?
        .iter()
        .all(|n| n == DIR))
}

/// The minimum bootstrap promise does not include a model, authentication,
/// gateway, grant, enabled provider or access to any remote memory.
pub(super) fn verified(site: &Site, root: &File) -> Result<ContentDigest, String> {
    site.fence(Identity::read(root)?)?;
    private(root)?;
    let auth = regular(root, Path::new("auth.toml"))?;
    ensure_private_regular(&auth).map_err(|_| STORAGE)?;
    let id = read(root, "installation_id", 128)?;
    if id.trim().len() != 36
        || !id.trim().bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err(INVALID.into());
    }
    let profile = site.profile_dir(root)?;
    for name in ["providers", "models", "memories", "knowledge", "sessions"] {
        let dir = open_dir_at(profile.as_fd(), Path::new(name)).map_err(|_| INVALID)?;
        ensure_owned_directory(&dir).map_err(|_| STORAGE)?;
    }
    let document = site.document(root)?;
    site.resolve(&document)?;
    site.revision(root, &document)
}

pub(super) fn prepare(site: &Site, root: Option<&File>) -> Result<Change, String> {
    let existing = match root {
        Some(dir) => {
            private(dir)?;
            if empty(dir)? {
                None
            } else {
                Some(verified(site, dir).map_err(|_| {
                    "Home ist bereits belegt und unvollständig. Ursprünglichen Einrichtungsbeleg fortsetzen oder mit harw setup status prüfen."
                })?)
            }
        }
        None => None,
    };
    if existing.is_none() && !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err("Diese Plattform unterstützt keinen sicheren Einrichtungswechsel. Lokale Ersteinrichtung verwenden.".into());
    }
    Ok(Change {
        before: digest(&(
            "harw.setup.bootstrap/v1",
            site.scope,
            root.is_some(),
            existing,
        ))?,
        after: existing,
        satisfied: existing.is_some(),
        preview: json!({
            "operation":if existing.is_some() {"verify_local_bootstrap"} else {"stage_and_create_private_home"},
            "creates_if_absent":PARTS,"private_receipts":true,"overwrite":false,
            "model_selection":false,"network":false,"provider_login":false,
            "storage":"local_profile_only","automatic_sync":false,
            "service_start":false,"system_install":false,"grants":false,
            "verification":["directory_ownership","auth_mode","installation_identity","local_storage","resolved_profile"],
        }),
    })
}

pub(super) fn ensure_target(site: &Site, root: &File, review: &Review) -> Result<(), String> {
    private(root)?;
    if review.satisfied {
        if Some(verified(site, root)?) != review.after {
            return Err(CHANGED.into());
        }
    } else if !empty(root)? {
        return Err(CHANGED.into());
    }
    Ok(())
}

pub(super) fn apply(
    site: &Site,
    journal: &Journal<'_>,
    receipt: &mut Receipt,
    deadline: i64,
) -> Result<(), String> {
    if receipt.image.is_none() {
        ensure_target(site, &journal.root, &receipt.review)?;
        live(deadline)?;
        let image = stage(site, journal)?;
        receipt.image = Some(image);
        // No publication is possible until this exact manifest is durable.
        journal.save(receipt)?;
    }
    let image = receipt.image.as_ref().ok_or(STORAGE)?;
    let staging = open_dir_at(journal.dir.as_fd(), Path::new(&stage_name(image.name)))
        .map_err(|_| STORAGE)?;
    private(&staging)?;
    check_layout(&journal.root, &staging, image)?;
    for (name, expected) in PARTS.iter().zip(&image.parts) {
        let path = Path::new(name);
        let source = entry_type_at(staging.as_fd(), path).map_err(|_| STORAGE)?;
        let target = entry_type_at(journal.root.as_fd(), path).map_err(|_| STORAGE)?;
        match (source, target) {
            (None, Some(_)) if part(&journal.root, path, false)? == *expected => continue,
            (Some(_), None) if part(&staging, path, false)? == *expected => {}
            _ => return Err(CHANGED.into()),
        }
        site.fence(receipt.root)?;
        private(&journal.root)?;
        if !same_file_at(journal.root.as_fd(), Path::new(DIR), &journal.dir).map_err(|_| STORAGE)?
            || !same_file_at(
                journal.dir.as_fd(),
                Path::new(&stage_name(image.name)),
                &staging,
            )
            .map_err(|_| STORAGE)?
        {
            return Err(CHANGED.into());
        }
        live(deadline)?;
        publish(&staging, &journal.root, path)?;
        journal.root.sync_all().map_err(|_| STORAGE)?;
        staging.sync_all().map_err(|_| STORAGE)?;
        if part(&journal.root, path, false)? != *expected {
            return Err(CHANGED.into());
        }
    }
    check_layout(&journal.root, &staging, image)?;
    verified(site, &journal.root)?;
    Ok(())
}

fn stage_name(name: ContentDigest) -> String {
    format!("staging-{name}")
}

fn stage(site: &Site, journal: &Journal<'_>) -> Result<Image, String> {
    if read_dir_names(journal.dir.as_fd())
        .map_err(|_| STORAGE)?
        .len()
        >= 512
    {
        return Err(STORAGE.into());
    }
    // A previous interrupted stage with no manifest is untrusted. Never
    // repair it in place, import its contents or remove an unknown file.
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| STORAGE)?;
    let name = ContentDigest::of(&random);
    let path = stage_name(name);
    if !mkdir_at(journal.dir.as_fd(), Path::new(&path), 0o700).map_err(|_| STORAGE)? {
        return Err(CHANGED.into());
    }
    let staging = open_dir_at(journal.dir.as_fd(), Path::new(&path)).map_err(|_| STORAGE)?;
    private(&staging)?;
    let destination = site.home.join(DIR).join(&path);
    let stage = Site::open(&destination)?;
    if stage.profile_name != site.profile_name
        || Identity::read(&stage.require_root()?)? != Identity::read(&staging)?
    {
        return Err(CHANGED.into());
    }
    crate::home::ensure_home(&destination).map_err(|_| STORAGE)?;
    verified(&stage, &staging)?;
    let config = stage.resolve(&stage.document(&staging)?)?;
    if config.harness.default_provider.is_some()
        || config.harness.default_model.is_some()
        || config.providers.values().any(|entry| entry.enabled)
    {
        return Err(INVALID.into());
    }
    let parts = PARTS
        .iter()
        .map(|name| part(&staging, Path::new(name), true))
        .collect::<Result<Vec<_>, _>>()?;
    staging.sync_all().map_err(|_| STORAGE)?;
    journal.dir.sync_all().map_err(|_| STORAGE)?;
    let image = Image {
        name,
        root: Identity::read(&staging)?,
        parts,
    };
    check_layout(&journal.root, &staging, &image)?;
    Ok(image)
}

fn check_layout(root: &File, staging: &File, image: &Image) -> Result<(), String> {
    let source = read_dir_names(staging.as_fd()).map_err(|_| STORAGE)?;
    let target = read_dir_names(root.as_fd()).map_err(|_| STORAGE)?;
    if image.root != Identity::read(staging)?
        || image.parts.len() != PARTS.len()
        || source.len() + target.len() != PARTS.len() + 1
        || !target.iter().any(|name| name == DIR)
    {
        return Err(CHANGED.into());
    }
    for (name, expected) in PARTS.iter().zip(&image.parts) {
        let dir = match (
            source.iter().any(|n| n == *name),
            target.iter().any(|n| n == *name),
        ) {
            (true, false) => staging,
            (false, true) => root,
            _ => return Err(CHANGED.into()),
        };
        if part(dir, Path::new(name), false)? != *expected {
            return Err(CHANGED.into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish(staging: &File, root: &File, path: &Path) -> Result<(), String> {
    rustix::fs::renameat_with(
        staging,
        path,
        root,
        path,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|_| CHANGED.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn publish(_: &File, _: &File, _: &Path) -> Result<(), String> {
    Err(STORAGE.into())
}

/// Bind every staged inode, mode, relative name and byte. Hard links,
/// symlinks, oversized material or a truncated walk fail the entire step.
fn part(dir: &File, path: &Path, sync: bool) -> Result<ContentDigest, String> {
    let entry = open_beneath(dir.as_fd(), path, OpenMode::read_only()).map_err(|_| STORAGE)?;
    let mut budget = 32 * 1024 * 1024;
    let mut items = vec![fingerprint(&entry, &mut budget, sync)?];
    if entry.metadata().map_err(|_| STORAGE)?.is_dir() {
        let fd = entry.try_clone().map_err(|_| STORAGE)?.into();
        let mut walk = walk_beneath_fd(
            fd,
            WalkLimits {
                max_depth: 16,
                max_entries: 4096,
                deadline: Some(Instant::now() + Duration::from_secs(5)),
            },
        )
        .map_err(|_| STORAGE)?;
        for child in walk.by_ref() {
            let item = child.map_err(|_| STORAGE)?;
            if !matches!(item.entry_type, EntryType::File | EntryType::Dir) {
                return Err(STORAGE.into());
            }
            let file = open_beneath(entry.as_fd(), &item.rel_path, OpenMode::read_only())
                .map_err(|_| STORAGE)?;
            items.push(digest(&(
                item.rel_path.as_os_str().as_encoded_bytes(),
                fingerprint(&file, &mut budget, sync)?,
            ))?);
        }
        if walk.stopped().is_some() {
            return Err(STORAGE.into());
        }
    }
    digest(&items)
}

fn fingerprint(file: &File, budget: &mut u64, sync: bool) -> Result<ContentDigest, String> {
    let meta = file.metadata().map_err(|_| STORAGE)?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(STORAGE.into());
    }
    let body = if meta.is_dir() {
        None
    } else {
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > *budget {
            return Err(STORAGE.into());
        }
        let mut data = Zeroizing::new(Vec::new());
        file.take(meta.len() + 1)
            .read_to_end(&mut data)
            .map_err(|_| STORAGE)?;
        if data.len() as u64 != meta.len() {
            return Err(CHANGED.into());
        }
        *budget -= meta.len();
        Some(ContentDigest::of(&data))
    };
    if sync {
        file.sync_all().map_err(|_| STORAGE)?;
    }
    digest(&(Identity::read(file)?, meta.mode(), body))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::setup_cmd::flow::{Goal, now};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn interrupted(site: &Site) -> TestResult<ContentDigest> {
        let root = site.create_root()?;
        let root_id = Identity::read(&root)?;
        let review = Review {
            version: 1,
            issued: now(),
            nonce: ContentDigest::of(b"bootstrap"),
            scope: site.scope,
            goal: Goal::Bootstrap,
            request: ContentDigest::of(b"fixture"),
            expected: None,
            root: None,
            before: ContentDigest::of(b"missing"),
            after: None,
            satisfied: false,
            plan: None,
        };
        let id = review.id()?;
        let journal = Journal::lock(site, root, id)?;
        let mut receipt = Receipt::new(review, root_id, None);
        journal.save(&receipt)?;
        let image = stage(site, &journal)?;
        let staged = open_dir_at(journal.dir.as_fd(), Path::new(&stage_name(image.name)))?;
        receipt.image = Some(image);
        journal.save(&receipt)?;
        publish(&staged, &journal.root, Path::new("auth.toml"))?;
        Ok(id)
    }

    #[test]
    fn exact_resume_recovers_published_part_without_replacing_it() -> TestResult {
        let temp = tempfile::tempdir()?;
        let site = Site::open(&temp.path().join("new"))?;
        let id = interrupted(&site)?;
        let auth = site.home.join("auth.toml");
        let identity = std::fs::metadata(&auth)?.ino();
        let journal = Journal::lock(&site, site.require_root()?, id)?;
        let mut receipt = journal.current()?.ok_or("missing receipt")?;
        apply(&site, &journal, &mut receipt, now() + 60)?;
        assert_eq!(std::fs::metadata(auth)?.ino(), identity);
        verified(&site, &journal.root)?;
        Ok(())
    }

    #[test]
    fn a_changed_or_substituted_destination_stops_before_any_more_publication() -> TestResult {
        let temp = tempfile::tempdir()?;
        let site = Site::open(&temp.path().join("new"))?;
        let id = interrupted(&site)?;
        let auth = site.home.join("auth.toml");
        std::fs::write(&auth, "# now edited by the operator\n")?;
        let journal = Journal::lock(&site, site.require_root()?, id)?;
        let mut receipt = journal.current()?.ok_or("missing receipt")?;
        assert!(apply(&site, &journal, &mut receipt, now() + 60).is_err());
        assert_eq!(
            std::fs::read_to_string(auth)?,
            "# now edited by the operator\n"
        );
        assert!(!site.home.join("cache").exists());
        Ok(())
    }
}
