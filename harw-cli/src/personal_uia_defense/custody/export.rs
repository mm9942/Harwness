//! One confirmed copy of one snapshot in the clear, as a new private file of
//! the owner. Harw sends it nowhere. The grant is used up by value, and an
//! unclear end is recorded as such and never repeated.

use std::{
    fs::File,
    io::{self, Write as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, entry_type_at, open_beneath, open_dir_nofollow, same_file_at,
    unlink_at,
};
use harw_session_host::HostError;
use harw_types::ContentDigest;
use serde::Serialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    CustodyEvent, EvidenceSnapshot, Result, Store,
    collect::{exact_path, open_exact},
    denied, digest,
};

/// The start, the end and, if that end was not stored safely, its correction.
pub(super) const EVENTS: usize = 3;

/// A free name in an open directory which only this account can change.
pub(super) struct Destination {
    path: String,
    name: String,
    parent: File,
}

/// Exists only after the owner confirmed exactly this copy.
pub(super) struct ExportGrant {
    pub id: ContentDigest,
    pub digest: ContentDigest,
    pub destination: Destination,
}

fn refused() -> HostError {
    denied(
        "Das Ziel muss eine neue Datei in einem eigenen, geschützten Verzeichnis außerhalb von Harw sein.",
    )
}

fn unconfirmed() -> HostError {
    HostError::Storage(
        "Export nicht bestätigt. Den Verlauf des Belegs prüfen, der Export wird nicht wiederholt."
            .into(),
    )
}

impl Destination {
    pub fn open(path: &Path, home: &Path) -> Result<Self> {
        let text = exact_path(path).ok_or_else(refused)?;
        let (directory, name) = text.rsplit_once('/').ok_or_else(refused)?;
        let home = home.canonicalize().map_err(|_| refused())?;
        let open = || -> io::Result<File> {
            if directory.is_empty() {
                open_dir_nofollow(Path::new("/")).map(File::from)
            } else {
                open_exact(directory)
            }
        };
        let parent = open().map_err(|_| refused())?;
        // No component is a link, so the text names the real place.
        if Path::new(text).starts_with(&home)
            || ensure_owned_directory(&parent).is_err()
            || !matches!(entry_type_at(parent.as_fd(), Path::new(name)), Ok(None))
        {
            return Err(refused());
        }
        Ok(Self {
            path: text.to_owned(),
            name: name.to_owned(),
            parent,
        })
    }

    pub fn describe(&self) -> Result<Value> {
        let parent = self.parent.metadata().map_err(|_| refused())?;
        Ok(json!({
            "path":self.path, "parent_device":parent.dev(), "parent_inode":parent.ino(),
        }))
    }

    /// Removes its own incomplete file again if anything fails.
    fn write(&self, bytes: &[u8]) -> io::Result<File> {
        let name = Path::new(&self.name);
        let file = open_beneath(self.parent.as_fd(), name, OpenMode::write_create_new(0o600))?;
        let finish = || -> io::Result<()> {
            (&file).write_all(bytes)?;
            file.sync_all()?;
            self.parent.sync_all()?;
            if !same_file_at(self.parent.as_fd(), name, &file)? {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(())
        };
        if let Err(error) = finish() {
            self.discard(&file);
            return Err(error);
        }
        Ok(file)
    }

    fn discard(&self, file: &File) {
        let name = Path::new(&self.name);
        if same_file_at(self.parent.as_fd(), name, file).unwrap_or(false) {
            let _ = unlink_at(self.parent.as_fd(), name);
            let _ = self.parent.sync_all();
        }
    }
}

#[derive(Serialize)]
struct Document<'a> {
    format: &'static str,
    snapshot: &'a EvidenceSnapshot,
    content: &'a str,
}

/// The start is stored before the file exists, so that a crash never leaves a
/// copy without a trace.
pub(super) fn export(store: &mut Store, grant: ExportGrant, actor: ContentDigest) -> Result<()> {
    let ExportGrant {
        id,
        digest: confirmed,
        destination,
    } = grant;
    let (snapshot, content) = store.open_readonly(id)?;
    if snapshot.digest != confirmed {
        return Err(HostError::Revoked);
    }
    let content = std::str::from_utf8(&content).map_err(|_| HostError::Revoked)?;
    let target = digest(&("harw.dod.evidence.destination.v1", &destination.path))?;
    let started = CustodyEvent::ExportStarted {
        destination: target,
    };
    store.append(vec![(id, started)], actor)?;
    let document = serde_json::to_vec(&Document {
        format: "harw.dod.evidence-export.v1",
        snapshot: store.snapshot(id)?,
        content,
    })
    .map(Zeroizing::new)
    .ok();
    if let Some(file) = document.and_then(|bytes| destination.write(&bytes).ok()) {
        let exported = CustodyEvent::Exported {
            destination: target,
        };
        if store.append(vec![(id, exported)], actor).is_ok() {
            return Ok(());
        }
        destination.discard(&file);
    }
    let unclear = CustodyEvent::ExportUnconfirmed {
        destination: target,
    };
    let _ = store.append(vec![(id, unclear)], actor);
    Err(unconfirmed())
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use super::super::tests::{TestResult, remote, snapshot};
    use super::*;
    use crate::personal_uia_defense::state::fixture::principal;

    fn private(path: &Path, mode: u32) -> TestResult {
        fs::create_dir(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    #[test]
    fn the_target_is_new_private_and_outside_of_harw() -> TestResult {
        let (root, _directory) = remote()?;
        let base = root.path().canonicalize()?;
        let home = base.join("home");
        private(&home, 0o700)?;
        private(&base.join("own"), 0o700)?;
        private(&base.join("shared"), 0o770)?;
        std::os::unix::fs::symlink(base.join("own"), base.join("link"))?;
        std::os::unix::fs::symlink(base.join("missing"), base.join("own/dangling"))?;
        fs::write(base.join("own/existing"), b"kept")?;
        for target in [
            "own/existing",
            "own/dangling",
            "link/new",
            "shared/new",
            "home/new",
            "absent/new",
            "own/../own/new",
            "own/existing/new",
        ] {
            assert!(
                Destination::open(&base.join(target), &home).is_err(),
                "{target}"
            );
        }
        assert!(Destination::open(Path::new("own/new"), &home).is_err());
        assert!(Destination::open(&base.join("own/new"), &base.join("absent")).is_err());
        let target = Destination::open(&base.join("own/new"), &home)?;
        assert!(!base.join("own/new").exists());

        // A name taken meanwhile is neither replaced nor removed.
        fs::write(base.join("own/new"), b"foreign")?;
        assert!(target.write(b"export").is_err());
        assert_eq!(fs::read(base.join("own/new"))?, b"foreign");
        Ok(())
    }

    #[test]
    fn an_export_is_recorded_before_and_after_the_private_file() -> TestResult {
        let (root, directory) = remote()?;
        let base = root.path().canonicalize()?;
        let home = base.join("home");
        private(&home, 0o700)?;
        private(&base.join("own"), 0o700)?;
        let owner = principal("assistant-a", "exec")?;
        let text = "{\"MESSAGE\":\"line\"}\n";
        let row = snapshot(text.as_bytes())?;
        let mut store = Store::open(&directory, &owner)?;
        store.add(row.clone(), text.as_bytes())?;
        let path = base.join("own/evidence.json");
        let grant = |digest| -> Result<ExportGrant> {
            Ok(ExportGrant {
                id: row.id,
                digest,
                destination: Destination::open(&path, &home)?,
            })
        };
        // Another content than the confirmed one leaves no trace anywhere.
        let other = grant(ContentDigest::of(b"other"))?;
        assert!(export(&mut store, other, owner.membership).is_err());
        assert!(!path.exists());
        assert_eq!(store.snapshot(row.id)?.custody.len(), 1);

        let first = grant(row.digest)?;
        let second = grant(row.digest)?;
        export(&mut store, first, owner.membership)?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o7777, 0o600);
        let value: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(value["format"], json!("harw.dod.evidence-export.v1"));
        assert_eq!(value["content"], json!(text));
        assert_eq!(value["snapshot"]["id"], json!(row.id));

        // The second one finds the name taken and keeps the first file.
        assert!(export(&mut store, second, owner.membership).is_err());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path)?)?["content"],
            json!(text)
        );
        let kinds: Vec<_> = store
            .snapshot(row.id)?
            .custody
            .iter()
            .map(|entry| json!(entry.event)["event"].clone())
            .collect();
        assert_eq!(
            json!(kinds),
            json!([
                "collected",
                "export_started",
                "exported",
                "export_started",
                "export_unconfirmed"
            ])
        );
        let stored = json!(store.snapshot(row.id)?).to_string();
        assert!(!stored.contains("evidence.json"));
        Ok(())
    }
}
