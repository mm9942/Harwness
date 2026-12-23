//! Exclusive desktop host identity, fixed to one local profile and workspace.

use std::{
    fs::File,
    io,
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, mkdir_at, open_beneath, open_dir_at,
    open_dir_nofollow, same_file_at,
};
use harw_types::ContentDigest;

const ROOT: &str = "local-tui-v1";
const LOCK: &str = ".owner.lock";

pub(super) struct Pin {
    pub(super) home: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) uid: u32,
    pub(super) profile: String,
    pub(super) fingerprint: String,
    pub(super) state: PathBuf,
    home_dir: File,
    profiles: File,
    profile_dir: File,
    workspace_dir: File,
    root: File,
    state_dir: File,
    lock: File,
    sessions: File,
    host: File,
}

impl Pin {
    pub(super) fn acquire(home: &Path, workspace: &Path) -> io::Result<Self> {
        let home = home.canonicalize()?;
        let workspace = workspace.canonicalize()?;
        let home_dir = File::from(open_dir_nofollow(&home)?);
        ensure_owned_directory(&home_dir)?;
        let profile = harw_home::active_profile_name(&home);
        let path = harw_home::profile_dir(&home, &profile).map_err(io::Error::other)?;
        let profiles = open_dir_at(home_dir.as_fd(), Path::new("profiles"))?;
        let profile_dir = open_dir_at(profiles.as_fd(), Path::new(&profile))?;
        ensure_owned_directory(&profiles)?;
        ensure_owned_directory(&profile_dir)?;
        let workspace_dir = File::from(open_dir_nofollow(&workspace)?);
        let meta = workspace_dir.metadata()?;
        let uid = rustix::process::geteuid().as_raw();
        let fingerprint = ContentDigest::of(&serde_json::to_vec(&(
            "harw.desktop.session-host/v1",
            &profile,
            uid,
            workspace.as_os_str().as_encoded_bytes(),
            meta.dev(),
            meta.ino(),
        ))?)
        .to_string();

        let root = private_child(&profile_dir, ROOT)?;
        let state_dir = private_child(&root, &fingerprint)?;
        let state = path.join(ROOT).join(&fingerprint);
        let lock = open_beneath(
            state_dir.as_fd(),
            Path::new(LOCK),
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "Für dieses Profil und Arbeitsverzeichnis läuft bereits eine lokale Sitzung.",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        let sessions = private_child(&state_dir, "sessions")?;
        let host = private_child(&state_dir, "host")?;
        state_dir.sync_all()?;
        let pin = Self {
            home,
            workspace,
            uid,
            profile,
            fingerprint,
            state,
            home_dir,
            profiles,
            profile_dir,
            workspace_dir,
            root,
            state_dir,
            lock,
            sessions,
            host,
        };
        pin.current()?;
        Ok(pin)
    }

    pub(super) fn current(&self) -> io::Result<()> {
        if self.uid != rustix::process::geteuid().as_raw()
            || self.profile != harw_home::active_profile_name(&self.home)
            || !current_path(&self.home, &self.home_dir)?
            || !current_path(&self.workspace, &self.workspace_dir)?
        {
            return Err(changed());
        }
        ensure_owned_directory(&self.home_dir)?;
        ensure_owned_directory(&self.profiles)?;
        ensure_owned_directory(&self.profile_dir)?;
        for dir in [&self.root, &self.state_dir, &self.sessions, &self.host] {
            private(dir)?;
        }
        ensure_private_regular(&self.lock)?;
        if self.lock.metadata()?.nlink() != 1 {
            return Err(changed());
        }
        for (parent, name, child) in [
            (&self.home_dir, "profiles", &self.profiles),
            (&self.profiles, self.profile.as_str(), &self.profile_dir),
            (&self.profile_dir, ROOT, &self.root),
            (&self.root, self.fingerprint.as_str(), &self.state_dir),
            (&self.state_dir, LOCK, &self.lock),
            (&self.state_dir, "sessions", &self.sessions),
            (&self.state_dir, "host", &self.host),
        ] {
            if !same_file_at(parent.as_fd(), Path::new(name), child)? {
                return Err(changed());
            }
        }
        Ok(())
    }
}

fn current_path(path: &Path, original: &File) -> io::Result<bool> {
    let now = File::from(open_dir_nofollow(path)?).metadata()?;
    let then = original.metadata()?;
    Ok((now.dev(), now.ino()) == (then.dev(), then.ino()))
}

fn private_child(parent: &File, name: &str) -> io::Result<File> {
    let name = Path::new(name);
    mkdir_at(parent.as_fd(), name, 0o700)?;
    let dir = open_dir_at(parent.as_fd(), name)?;
    private(&dir)?;
    parent.sync_all()?;
    Ok(dir)
}

fn private(dir: &File) -> io::Result<()> {
    ensure_owned_directory(dir)?;
    if dir.metadata()?.mode() & 0o077 != 0 {
        return Err(changed());
    }
    Ok(())
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Die Bindung der lokalen Sitzung hat sich geändert.",
    )
}
