//! All object lookup, including metadata for listings, passes through openat2.
//! Do not fall back when a kernel or seccomp policy lacks these resolution flags.
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};

pub(crate) fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "outside approved publication scope",
    )
}

pub(crate) fn display_name(name: &OsStr) -> String {
    // Escape unrepresentable bytes without conflating their wire identities.
    match name.to_str() {
        Some(value) if value.trim().is_empty() => format!("[{}]", hex::encode(value.as_bytes())),
        Some(value) => harw_untrusted_text::escape_line(value, 255),
        None => name
            .as_bytes()
            .iter()
            .flat_map(|b| std::ascii::escape_default(*b))
            .map(char::from)
            .collect(),
    }
}

fn denied_component(name: &OsStr) -> bool {
    let lower = name.as_bytes().to_ascii_lowercase();
    let name = String::from_utf8_lossy(&lower);
    let stripped = name.trim_start_matches('.');
    // Dot directories and dot configuration files are private by default. A small
    // set of document names remains visible when the client asks for hidden files.
    let hidden_document = name == ".draft"
        || name == ".hidden"
        || [".txt", ".md", ".pdf", ".epub"]
            .iter()
            .any(|ext| name.ends_with(ext));
    (name.starts_with('.') && !hidden_document)
        || [
            "harw",
            "harwness",
            "vault",
            "vaults",
            "secrets",
            "keyrings",
            "keychain",
            "private",
            "ssh",
            "gnupg",
            "wallet",
            "wallets",
            "keystore",
            "auth",
            "netrc",
            "shadow",
            "passwd",
            "kubeconfig",
            "authorized_keys",
            "known_hosts",
            "login data",
            "cookies",
            "local state",
        ]
        .contains(&stripped)
        || [
            "credential",
            "private_key",
            "private-key",
            "secret",
            "password",
            "token",
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            "id_dsa",
        ]
        .iter()
        .any(|part| name.contains(part))
        || [
            "auth.",
            "keyring.",
            "vault.",
            "wallet.",
            "keystore.",
            "env.",
            "harw-cloud-files.",
        ]
        .iter()
        .any(|prefix| stripped.starts_with(prefix))
        || [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".kdbx",
            ".kdb",
            ".gpg",
            ".asc",
            ".jks",
            ".keystore",
            ".ppk",
            ".age",
            ".env",
        ]
        .iter()
        .any(|ext| name.ends_with(ext))
}

fn permitted(rel: &Path) -> bool {
    !rel.parent().is_some_and(|parent| {
        parent
            .components()
            .any(|c| matches!(c,Component::Normal(name) if name.as_bytes().starts_with(b".")))
    }) && rel.as_os_str().len() <= 4096
        && rel.components().count() <= 64
        && rel.components().all(|c| match c {
            Component::Normal(name) => !denied_component(name),
            Component::CurDir => true,
            _ => false,
        })
}

pub(crate) fn directory_at(path: &Path) -> io::Result<File> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(denied());
    }
    Ok(openat2(
        rustix::fs::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )?
    .into())
}

pub(crate) fn open_object(root: &File, rel: &Path) -> io::Result<File> {
    if !permitted(rel) {
        return Err(denied());
    }
    let selector = if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    };
    let fd: File = openat2(
        root,
        selector,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )?
    .into();
    let meta = fd.metadata()?;
    if !(meta.is_dir() || meta.is_file() && meta.nlink() == 1)
        || (meta.is_dir()
            && rel
                .file_name()
                .is_some_and(|x| x.as_bytes().starts_with(b".")))
    {
        return Err(denied());
    }
    // Reopen the *already classified* object via the verified process fd table,
    // so even substitution with a device node cannot trigger a device open.
    let proc = rustix_linux_procfs::proc_self_fd()?;
    Ok(rustix::fs::openat(
        proc,
        fd.as_raw_fd().to_string(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// Opens a folder without any name rule. Only for the host's own trash,
/// leftovers and removal, never for a path of a client.
pub(crate) fn raw_directory(dir: &File, rel: &Path) -> io::Result<File> {
    let selector = if rel.as_os_str().is_empty() {
        Path::new(".")
    } else {
        rel
    };
    Ok(openat2(
        dir,
        selector,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )?
    .into())
}

/// Where the object lies now, however it was moved since it was opened.
fn kernel_path(file: &File) -> io::Result<PathBuf> {
    let link = rustix::fs::readlinkat(
        rustix_linux_procfs::proc_self_fd()?,
        file.as_raw_fd().to_string(),
        Vec::new(),
    )?;
    Ok(OsString::from_vec(link.into_bytes()).into())
}

/// Whether a mount point lies at or below the absolute path `literal`.
pub(crate) fn holds_mount(literal: &Path) -> io::Result<bool> {
    let table = std::fs::read("/proc/self/mountinfo")?;
    Ok(table
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.split(|byte| *byte == b' ').nth(4))
        .any(|point| Path::new(OsStr::from_bytes(&unescape_octal(point))).starts_with(literal)))
}

/// The kernel writes space, tab, line feed and backslash as `\040` and so on.
fn unescape_octal(field: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        if let [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = rest {
            plain.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
            rest = tail;
        } else {
            plain.push(first);
            rest = tail;
        }
    }
    plain
}

pub(crate) fn revision(m: &Metadata) -> String {
    let mut hash = blake3::Hasher::new();
    for v in [
        m.dev(),
        m.ino(),
        m.len(),
        m.mode() as u64,
        m.nlink(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.ctime() as u64,
        m.ctime_nsec() as u64,
    ] {
        hash.update(&v.to_le_bytes());
    }
    hash.finalize().to_hex().to_string()
}

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()))
}
pub(crate) struct Account {
    pub home: PathBuf,
    pinned: File,
    private: Vec<PathBuf>,
    // Open handles prevent inode recycling. A renamed private directory remains
    // private while this publisher is running, including in overlapping exports.
    private_handles: HashMap<(u64, u64), File>,
}
fn harw_root_for_store(state: &Path) -> Option<PathBuf> {
    let mut parents = state.ancestors();
    for name in ["cloud-files-v1", "remote", "session-host"] {
        if parents.next()?.file_name()? != name {
            return None;
        }
    }
    parents.next()?; // selected profile
    if parents.next()?.file_name()? != "profiles" {
        return None;
    }
    Some(parents.next()?.to_owned())
}
// Each Cloud credential is a single absolute path, even if its name contains a colon.
// Preserve the configured location as well as the file identity pinned by open_scope.
fn cloud_credential_paths(
    lookup: impl FnMut(&'static str) -> Option<std::ffi::OsString>,
) -> impl Iterator<Item = PathBuf> {
    [
        "HARW_CLOUD_ASSISTANT_KEY_FILE",
        "HARW_CLOUD_LIBRARY_KEY_FILE",
    ]
    .into_iter()
    .filter_map(lookup)
    .map(PathBuf::from)
    .filter(|path| path.is_absolute())
}

pub(crate) fn unprivileged_uid() -> io::Result<nix::unistd::Uid> {
    let ids = nix::unistd::getresuid()?;
    let uid = ids.real;
    if uid.is_root()
        || uid != ids.effective
        || uid != ids.saved
        || !rustix::thread::capabilities(None)?.permitted.is_empty()
    {
        return Err(denied());
    }
    Ok(uid)
}
pub(crate) fn owner_root_uid() -> io::Result<nix::unistd::Uid> {
    let ids = nix::unistd::getresuid()?;
    if !ids.real.is_root() || ids.real != ids.effective || ids.real != ids.saved {
        return Err(denied());
    }
    Ok(ids.real)
}

impl Account {
    pub fn current(state: &Path) -> io::Result<Self> {
        Self::for_uid(state, unprivileged_uid()?)
    }
    pub fn owner_root(state: &Path) -> io::Result<Self> {
        let account = Self::for_uid(state, owner_root_uid()?)?;
        if account.home != Path::new("/root") {
            return Err(denied());
        }
        Ok(account)
    }
    pub fn owner_filesystem(&self) -> io::Result<Self> {
        owner_root_uid()?;
        if self.home != Path::new("/root") {
            return Err(denied());
        }
        let mut private = self.private.clone();
        private.extend(
            [
                "/etc/gshadow",
                "/etc/gshadow-",
                "/etc/shadow-",
                "/proc",
                "/sys",
                "/dev",
                "/run",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
        Self::open_scope(PathBuf::from("/"), private, 0)
    }
    fn for_uid(state: &Path, uid: nix::unistd::Uid) -> io::Result<Self> {
        let home = nix::unistd::User::from_uid(uid)?.ok_or_else(denied)?.dir;
        let mut private = vec![state.to_owned()];
        // The listener can select --home independently of HARW_HOME. Its
        // store is <harw home>/profiles/<profile>/session-host/remote/cloud-files-v1.
        if let Some(host) = harw_root_for_store(state) {
            private.push(host);
        }
        private.extend(cloud_credential_paths(std::env::var_os));
        for key in [
            "HARW_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "GNUPGHOME",
            "CARGO_HOME",
            "DOCKER_CONFIG",
            "KUBECONFIG",
            "AWS_SHARED_CREDENTIALS_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "SSH_AUTH_SOCK",
        ] {
            if let Some(value) = std::env::var_os(key).filter(|v| !v.is_empty()) {
                for path in std::env::split_paths(&value) {
                    if !path.is_absolute() {
                        return Err(denied());
                    }
                    private.push(if path.exists() {
                        path.canonicalize()?
                    } else {
                        path
                    });
                }
            }
        }
        Self::at(home, private, uid.as_raw())
    }
    pub(crate) fn at(home: PathBuf, private: Vec<PathBuf>, uid: u32) -> io::Result<Self> {
        if home.parent().is_none() {
            return Err(denied());
        }
        Self::open_scope(home, private, uid)
    }

    fn open_scope(home: PathBuf, private: Vec<PathBuf>, uid: u32) -> io::Result<Self> {
        let pinned = directory_at(&home)?;
        if pinned.metadata()?.uid() != uid {
            return Err(denied());
        }
        // Local ext, XFS, Btrfs, tmpfs and overlayfs. Network and userspace
        // filesystems can stall unboundedly or synthesize arbitrary metadata.
        if !matches!(
            rustix::fs::fstatfs(&pinned)?.f_type as u64,
            0xef53 | 0x58465342 | 0x9123683e | 0x01021994 | 0x794c7630
        ) {
            return Err(io::Error::other("unsupported publication filesystem"));
        }
        open_object(&pinned, Path::new(""))?;
        let mut private = private;
        for conventional in [
            ".harw",
            ".ssh",
            ".gnupg",
            ".aws",
            ".azure",
            ".kube",
            ".docker",
            ".config",
            ".local",
            ".cache",
            ".mozilla",
            ".pki",
            ".password-store",
            ".git-credentials",
            ".npmrc",
            ".netrc",
            ".authinfo",
            ".bash_history",
            ".zsh_history",
            ".codex",
            ".cargo",
            ".gnome2",
            ".thunderbird",
        ] {
            private.push(home.join(conventional));
        }
        let mut private_handles = HashMap::new();
        // Canonicalize only owner-selected denial paths. Client selectors never
        // enter this code. A .ssh symlink into Documents protects its target too.
        let mut resolved = Vec::new();
        for path in &private {
            let absolute = match path.canonicalize() {
                Ok(path) => path,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let Ok(rel) = absolute.strip_prefix(&home) else {
                continue;
            };
            let rel = if rel.as_os_str().is_empty() {
                Path::new(".")
            } else {
                rel
            };
            let fd: File = match openat2(
                &pinned,
                rel,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            ) {
                Ok(fd) => fd.into(),
                Err(rustix::io::Errno::XDEV) => continue,
                Err(e) => return Err(e.into()),
            };
            private_handles.insert(identity(&fd)?, fd);
            resolved.push(absolute);
        }
        private.extend(resolved);
        Ok(Self {
            home,
            pinned,
            private,
            private_handles,
        })
    }
    pub fn allowed(&self, rel: &Path) -> bool {
        permitted(rel)
            && !self
                .private
                .iter()
                .any(|p| self.home.join(rel).starts_with(p))
    }
    /// Whether a change may give an entry this path. A folder whose name starts
    /// with a dot is never served, so it could not be found again. `rel` is
    /// relative to the account's home.
    pub fn may_name(&self, rel: &Path, folder: bool) -> bool {
        self.allowed(rel)
            && !(folder
                && rel
                    .file_name()
                    .is_some_and(|name| name.as_bytes().starts_with(b".")))
    }
    /// The pinned home, for the host's own trash and leftovers.
    pub fn base(&self) -> &File {
        &self.pinned
    }
    /// Whether `folder` is or contains anything private. `literal` is its
    /// absolute path. Private objects that were renamed since the start are
    /// found through their handles; this needs no permission on them.
    pub fn holds_private(&self, folder: &File, literal: &Path) -> io::Result<bool> {
        if self.private.iter().any(|path| path.starts_with(literal))
            || self.private_handles.contains_key(&identity(folder)?)
        {
            return Ok(true);
        }
        let folder = kernel_path(folder)?;
        for private in self.private_handles.values() {
            if kernel_path(private)?.starts_with(&folder) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn verify_directory(&self, dir: &File, approved_root: &File) -> io::Result<()> {
        let home_id = identity(&self.pinned)?;
        let approved_id = identity(approved_root)?;
        let mut found_root = false;
        let mut current = dir.try_clone()?;
        for _ in 0..=64 {
            let id = identity(&current)?;
            if self.private_handles.contains_key(&id) {
                return Err(denied());
            }
            found_root |= id == approved_id;
            if id == home_id {
                return if found_root { Ok(()) } else { Err(denied()) };
            }
            current = rustix::fs::openat(
                &current,
                "..",
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into();
        }
        Err(denied())
    }
    // The caller has verified the listing directory and will recheck it after
    // enumeration. The name is a single raw directory entry component.
    pub fn child(&self, parent: &File, name: &OsStr) -> io::Result<File> {
        let file = open_object(parent, Path::new(name))?;
        if self.private_handles.contains_key(&identity(&file)?) {
            return Err(denied());
        }
        Ok(file)
    }
    /// The verified folder that holds `rel`. `rel` itself need not exist.
    pub fn open_parent(&self, root: &File, rel: &Path) -> io::Result<File> {
        if !permitted(rel) || rel.file_name().is_none() {
            return Err(denied());
        }
        let parent = open_object(root, rel.parent().unwrap_or(Path::new("")))?;
        self.verify_directory(&parent, root)?;
        Ok(parent)
    }
    pub fn open_entry(&self, root: &File, rel: &Path) -> io::Result<File> {
        if !permitted(rel) {
            return Err(denied());
        }
        let Some(leaf) = rel.file_name() else {
            self.verify_directory(root, root)?;
            return root.try_clone();
        };
        let parent = self.open_parent(root, rel)?;
        let file = self.child(&parent, leaf)?;
        self.verify_directory(&parent, root)?;
        Ok(file)
    }
    pub fn open_root(&self, rel: &Path) -> io::Result<File> {
        if !self.allowed(rel) || identity(&directory_at(&self.home)?)? != identity(&self.pinned)? {
            return Err(denied());
        }
        let file = self.open_entry(&self.pinned, rel)?;
        if !file.metadata()?.is_dir() {
            return Err(denied());
        }
        self.verify_directory(&file, &self.pinned)?;
        Ok(file)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordinary_hidden_files_visible_but_secrets_denied_at_any_depth() {
        assert!(permitted(Path::new("Documents/.draft")));
        for denied in [
            "a/.ssh/id_rsa",
            ".harw/vault",
            "Documents/credentials.json",
            "Documents/backup.pem",
            ".local/share/keyrings",
            "../outside",
            "/absolute",
        ] {
            assert!(!permitted(Path::new(denied)), "{denied}");
        }
    }
    #[test]
    fn open_only_confined_regular_files_and_dirs() -> io::Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let tmp = tempfile::tempdir()?;
        let root = File::open(tmp.path())?;
        fs::write(tmp.path().join("ordinary"), b"abc")?;
        assert!(
            open_object(&root, Path::new("ordinary"))?
                .metadata()?
                .is_file()
        );
        fs::hard_link(tmp.path().join("ordinary"), tmp.path().join("another"))?;
        symlink("/etc", tmp.path().join("alias"))?;
        for rel in [
            "ordinary",
            "alias",
            "alias/passwd",
            "../outside",
            "/etc/passwd",
        ] {
            assert!(open_object(&root, Path::new(rel)).is_err(), "{rel}");
        }
        // /proc is a separate mount on Linux even when our fixture cannot mount anything.
        assert!(open_object(&File::open("/")?, Path::new("proc/version")).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    #[test]
    fn hidden_directories_remain_private_even_with_document_names() {
        assert!(!permitted(Path::new("Documents/.draft/work")));
    }
    #[test]
    fn cloud_credentials_stay_private_across_overlapping_exports_and_renames() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        let root = t.path();
        let home = root.join("home");
        std::fs::create_dir(&home)?;
        let assistant = home.join("opaque:data");
        let library = root.join("catalog");
        File::create(&assistant)?;
        File::create(&library)?;
        File::create(home.join("ordinary"))?;
        let private = cloud_credential_paths(|name| match name {
            "HARW_CLOUD_ASSISTANT_KEY_FILE" => Some(assistant.clone().into_os_string()),
            "HARW_CLOUD_LIBRARY_KEY_FILE" => Some(library.clone().into_os_string()),
            _ => None,
        });
        let uid = rustix::process::geteuid().as_raw();
        let account = Account::at(home.clone(), private.collect(), uid)?;
        // The separate filesystem export inherits the account's private paths.
        let filesystem = Account::at(root.into(), account.private.clone(), uid)?;
        assert!(!account.allowed(Path::new("opaque:data")));
        assert!(!filesystem.allowed(Path::new("home/opaque:data")));
        assert!(!filesystem.allowed(Path::new("catalog")));
        assert!(filesystem.allowed(Path::new("home/ordinary")));

        std::fs::rename(&assistant, home.join("moved"))?;
        std::fs::rename(&library, root.join("archived"))?;
        let home_root = account.open_root(Path::new(""))?;
        let full_root = filesystem.open_root(Path::new(""))?;
        assert!(account.child(&home_root, OsStr::new("moved")).is_err());
        assert!(
            filesystem
                .child(&full_root, OsStr::new("archived"))
                .is_err()
        );
        assert!(
            filesystem
                .open_entry(&full_root, Path::new("home/moved"))
                .is_err()
        );
        assert!(
            filesystem
                .open_entry(&full_root, Path::new("home/ordinary"))
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn configured_private_tree_denied_through_an_overlapping_selector() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        let account = Account::at(
            t.path().into(),
            vec![t.path().join("Documents/State")],
            rustix::process::geteuid().as_raw(),
        )?;
        assert!(!account.allowed(Path::new("Documents/State/db")));
        Ok(())
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;
    #[test]
    fn a_folder_with_something_private_is_found_even_after_a_rename() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        let home = t.path().canonicalize()?;
        let state = home.join("Documents/State");
        std::fs::create_dir_all(&state)?;
        std::fs::create_dir_all(home.join("Pictures/deep"))?;
        let account = Account::at(
            home.clone(),
            vec![state.clone()],
            rustix::process::geteuid().as_raw(),
        )?;
        let holds = |rel: &str| {
            let folder = raw_directory(account.base(), Path::new(rel))?;
            account.holds_private(&folder, &home.join(rel))
        };
        assert!(holds("Documents")?);
        assert!(holds("Documents/State")?);
        assert!(!holds("Pictures")?);
        std::fs::rename(&state, home.join("Pictures/deep/archive"))?;
        assert!(holds("Pictures")?);
        assert!(holds("Pictures/deep/archive")?);
        // The configured place itself stays protected.
        assert!(holds("Documents")?);
        Ok(())
    }
    #[test]
    fn a_new_folder_name_may_not_start_with_a_dot() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        let account = Account::at(
            t.path().into(),
            Vec::new(),
            rustix::process::geteuid().as_raw(),
        )?;
        assert!(account.may_name(Path::new("Documents/.draft"), false));
        assert!(!account.may_name(Path::new("Documents/.draft"), true));
        assert!(account.may_name(Path::new("Documents/new"), true));
        for name in ["Documents/.profile", "Documents/server.key", ".draft/new"] {
            assert!(!account.may_name(Path::new(name), false), "{name}");
        }
        Ok(())
    }
    #[test]
    fn mount_points_are_read_with_their_escapes() -> io::Result<()> {
        assert_eq!(unescape_octal(br"/mnt/a\040b\134c\9"), br"/mnt/a b\c\9");
        assert!(holds_mount(Path::new("/proc"))?);
        let t = tempfile::tempdir()?;
        assert!(!holds_mount(t.path())?);
        Ok(())
    }
    #[test]
    fn a_raw_folder_never_leaves_its_start() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        std::fs::create_dir(t.path().join(".own"))?;
        std::os::unix::fs::symlink("/etc", t.path().join("link"))?;
        let start = File::open(t.path())?;
        assert!(raw_directory(&start, Path::new(".own")).is_ok());
        assert!(raw_directory(&start, Path::new("")).is_ok());
        for outside in ["link", "..", "/etc"] {
            assert!(raw_directory(&start, Path::new(outside)).is_err());
        }
        Ok(())
    }
    #[test]
    fn configured_private_root_stays_denied_after_rename() -> io::Result<()> {
        let t = tempfile::tempdir()?;
        let home = t.path();
        let state = home.join("HarwState");
        std::fs::create_dir_all(state.join("ordinary"))?;
        let account = Account::at(
            home.into(),
            vec![state.clone()],
            rustix::process::geteuid().as_raw(),
        )?;
        std::fs::rename(state, home.join("archive"))?;
        assert!(account.open_root(Path::new("archive/ordinary")).is_err());
        Ok(())
    }
}
