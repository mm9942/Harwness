use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Permissions};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harw_fsutil::walk::walk_beneath_opened;
use harw_fsutil::{
    EntryType, OpenMode, WalkLimits, ensure_owned_directory, mkdir_at, open_beneath, open_dir_at,
    open_dir_nofollow, same_file_at,
};
use harw_job_core::AttemptId;

use super::{
    CompileBundlePlan, CompileFileMode, PinnedBundle, PinnedCompileInputs, bundle_plan::MAX_DEPTH,
};

pub(super) const SOURCE: &str = "source";
pub(super) const TOOLCHAIN: &str = "toolchain";
pub(super) const OUTPUT: &str = "output";
pub(super) const CARGO_HOME: &str = "cargo-home";
const MAX_TREE_WALK_TIME: Duration = Duration::from_secs(30);

/// A fresh workspace for one durably claimed attempt. File operations stay
/// relative to its opened directories. Callers verify the names too, because
/// the sandbox can only bind a workspace through its pathname.
pub(super) struct MaterializedCompile {
    path: PathBuf,
    parent: File,
    root: File,
    source: File,
    toolchain: File,
    output: File,
}

impl MaterializedCompile {
    pub(super) fn create(
        parent_path: &Path,
        attempt: &AttemptId,
        inputs: &PinnedCompileInputs,
    ) -> io::Result<Self> {
        let parent = open_private_root(parent_path)?;
        let root = create_dir(&parent, Path::new(attempt.as_str()))?;
        let source = create_dir(&root, Path::new(SOURCE))?;
        let toolchain = create_dir(&root, Path::new(TOOLCHAIN))?;
        let output = create_dir(&root, Path::new(OUTPUT))?;
        write_tree(&source, &inputs.source)?;
        write_tree(&toolchain, &inputs.toolchain)?;
        let cargo = create_dir(&output, Path::new(CARGO_HOME))?;
        if let Some((_, dependencies)) = &inputs.dependencies {
            write_tree(&cargo, dependencies)?;
            verify_tree(&cargo, &dependencies.plan)?;
        }
        let stage = Self {
            path: parent_path.join(attempt.as_str()),
            parent,
            root,
            source,
            toolchain,
            output,
        };
        stage.verify(inputs)?;
        Ok(stage)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn verify(&self, inputs: &PinnedCompileInputs) -> io::Result<()> {
        self.verify_location()?;
        verify_tree(&self.source, &inputs.source.plan)?;
        verify_tree(&self.toolchain, &inputs.toolchain.plan)?;
        self.verify_location()
    }

    pub(super) fn verify_location(&self) -> io::Result<()> {
        let (Some(parent_path), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(invalid_tree());
        };
        let expected = self.parent.metadata()?;
        let current = open_private_root(parent_path)?.metadata()?;
        if (expected.dev(), expected.ino()) != (current.dev(), current.ino())
            || !same_file_at(self.parent.as_fd(), Path::new(name), &self.root)?
        {
            return Err(invalid_tree());
        }
        verify_dir(&self.root, expected.uid(), expected.dev())?;
        for (name, dir) in [
            (SOURCE, &self.source),
            (TOOLCHAIN, &self.toolchain),
            (OUTPUT, &self.output),
        ] {
            if !same_file_at(self.root.as_fd(), Path::new(name), dir)? {
                return Err(invalid_tree());
            }
            verify_dir(dir, expected.uid(), expected.dev())?;
        }
        Ok(())
    }

    pub(super) fn reopen(parent_path: &Path, attempt: &AttemptId) -> io::Result<Self> {
        let parent = open_private_root(parent_path)?;
        let root = open_dir_at(parent.as_fd(), Path::new(attempt.as_str()))?;
        let source = open_dir_at(root.as_fd(), Path::new(SOURCE))?;
        let toolchain = open_dir_at(root.as_fd(), Path::new(TOOLCHAIN))?;
        let output = open_dir_at(root.as_fd(), Path::new(OUTPUT))?;
        let stage = Self {
            path: parent_path.join(attempt.as_str()),
            parent,
            root,
            source,
            toolchain,
            output,
        };
        stage.verify_location()?;
        Ok(stage)
    }

    pub(super) fn read_artifact<T>(
        &self,
        relative: &Path,
        max: u64,
        read: impl FnOnce(&mut dyn Read, u64) -> io::Result<T>,
    ) -> io::Result<T> {
        self.verify_location()?;
        let parent = relative.parent().ok_or_else(invalid_tree)?;
        let name = Path::new(relative.file_name().ok_or_else(invalid_tree)?);
        let dir = open_beneath(self.output.as_fd(), parent, OpenMode::read_only())?;
        if harw_fsutil::entry_type_at(dir.as_fd(), name)? != Some(EntryType::File) {
            return Err(invalid_tree());
        }
        let file = open_beneath(dir.as_fd(), name, OpenMode::read_only())?;
        let owner = self.output.metadata()?;
        let before = file.metadata()?;
        let accepted = |meta: &std::fs::Metadata| {
            meta.is_file()
                && meta.uid() == owner.uid()
                && meta.dev() == owner.dev()
                && meta.nlink() == 1
                && (0 < meta.len() && meta.len() <= max)
                && meta.mode() & 0o7022 == 0
                && meta.mode() & 0o100 != 0
        };
        if !accepted(&before) {
            return Err(invalid_tree());
        }
        let mut reader = (&file).take(before.len());
        let result = read(&mut reader, before.len())?;
        let after = file.metadata()?;
        if !accepted(&after)
            || reader.limit() != 0
            || before.len() != after.len()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
            || !same_file_at(dir.as_fd(), name, &file)?
        {
            return Err(invalid_tree());
        }
        self.verify_location()?;
        Ok(result)
    }
}

pub(super) fn open_private_root(path: &Path) -> io::Result<File> {
    let relative = path.strip_prefix("/").map_err(|_| invalid_tree())?;
    let system = open_dir_nofollow(Path::new("/"))?;
    let root = open_beneath(system.as_fd(), relative, OpenMode::read_only())?;
    ensure_owned_directory(&root)?;
    if root.metadata()?.mode() & 0o7777 != 0o700 {
        return Err(invalid_tree());
    }
    Ok(root)
}

fn create_dir(parent: &File, name: &Path) -> io::Result<File> {
    if !mkdir_at(parent.as_fd(), name, 0o700)? {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    let directory = open_dir_at(parent.as_fd(), name)?;
    let expected = parent.metadata()?;
    verify_dir(&directory, expected.uid(), expected.dev())?;
    parent.sync_all()?;
    Ok(directory)
}

fn verify_dir(dir: &File, uid: u32, device: u64) -> io::Result<()> {
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.dev() != device || meta.mode() & 0o7777 != 0o700
    {
        return Err(invalid_tree());
    }
    Ok(())
}

fn write_tree(root: &File, bundle: &PinnedBundle) -> io::Result<()> {
    bundle.unchanged()?;
    let mut created = BTreeSet::new();
    let mut buffer = vec![0; 128 * 1024];
    for file in bundle.plan.files() {
        let path = Path::new(file.path());
        let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
            return Err(invalid_tree());
        };
        let mut dir = root.try_clone()?;
        let mut relative = PathBuf::new();
        for component in parent.iter() {
            relative.push(component);
            let name = Path::new(component);
            dir = if created.insert(relative.clone()) {
                create_dir(&dir, name)?
            } else {
                open_dir_at(dir.as_fd(), name)?
            };
        }
        let mut output = open_beneath(
            dir.as_fd(),
            Path::new(leaf),
            OpenMode::write_create_new(0o600),
        )?;
        bundle.copy_entry(file, &mut output, &mut buffer)?;
        output.set_permissions(Permissions::from_mode(file_permissions(file.mode())))?;
        output.sync_all()?;
        dir.sync_all()?;
    }
    bundle.unchanged()
}

fn verify_tree(root: &File, plan: &CompileBundlePlan) -> io::Result<()> {
    let mut expected = BTreeMap::new();
    for file in plan.files() {
        let path = Path::new(file.path());
        expected.insert(path, EntryType::File);
        for ancestor in path
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
        {
            expected.insert(ancestor, EntryType::Dir);
        }
    }
    let owner = root.metadata()?;
    let mut walk = walk_beneath_opened(
        root.as_fd(),
        WalkLimits {
            max_depth: MAX_DEPTH,
            max_entries: expected.len(),
            deadline: Some(Instant::now() + MAX_TREE_WALK_TIME),
        },
    )?;
    for entry in walk.by_ref() {
        let entry = entry?;
        if expected.remove(entry.rel_path.as_path()) != Some(entry.entry_type) {
            return Err(invalid_tree());
        }
        if entry.entry_type == EntryType::Dir {
            let dir = open_beneath(root.as_fd(), &entry.rel_path, OpenMode::read_only())?;
            verify_dir(&dir, owner.uid(), owner.dev())?;
        }
    }
    if walk.stopped().is_some() || !expected.is_empty() {
        return Err(invalid_tree());
    }

    for planned in plan.files() {
        let path = Path::new(planned.path());
        let mut file = open_beneath(root.as_fd(), path, OpenMode::read_only())?;
        let len = planned.bundle_range().len() as u64;
        let verify_file = |file: &File| -> io::Result<()> {
            let meta = file.metadata()?;
            if !meta.is_file()
                || meta.uid() != owner.uid()
                || meta.dev() != owner.dev()
                || meta.nlink() != 1
                || meta.len() != len
                || meta.mode() & 0o7777 != file_permissions(planned.mode())
            {
                return Err(invalid_tree());
            }
            Ok(())
        };
        verify_file(&file)?;
        let mut digest = blake3::Hasher::new();
        digest.update_reader((&mut file).take(len + 1))?;
        if digest.finalize().as_bytes() != planned.digest().as_bytes() {
            return Err(invalid_tree());
        }
        verify_file(&file)?;
        let opened = file.metadata()?;
        let current = open_beneath(root.as_fd(), path, OpenMode::read_only())?.metadata()?;
        if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
            return Err(invalid_tree());
        }
    }
    Ok(())
}

const fn file_permissions(mode: CompileFileMode) -> u32 {
    match mode {
        CompileFileMode::Data => 0o400,
        CompileFileMode::Executable => 0o500,
    }
}

fn invalid_tree() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "compile workspace differs from its pinned plan",
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use harw_types::ContentDigest;
    use serde_json::json;

    use super::*;

    fn bundle(role: &str, files: &[(&str, &str, &[u8])]) -> Vec<u8> {
        let files_json: Vec<_> = files
            .iter()
            .map(|(path, mode, bytes)| json!({
                "path": path, "mode": mode, "bytes": bytes.len(), "digest": ContentDigest::of(bytes)
            }))
            .collect();
        let manifest =
            serde_json::to_vec(&json!({"version": 1, "role": role, "files": files_json})).unwrap();
        let mut bundle = b"HARW-COMPILE-BUNDLE\0".to_vec();
        bundle.extend(u32::try_from(manifest.len()).unwrap().to_be_bytes());
        bundle.extend(manifest);
        for (_, _, bytes) in files {
            bundle.extend_from_slice(bytes);
        }
        bundle
    }

    fn inputs(root: &Path) -> PinnedCompileInputs {
        let source = bundle(
            "source",
            &[
                (
                    ".cargo/config.toml",
                    "data",
                    b"[alias]\nxtask = \"run --package xtask --quiet --\"",
                ),
                ("Cargo.lock", "data", b"pinned-lock"),
                ("Cargo.toml", "data", b"pinned-manifest"),
                ("src/lib.rs", "data", b"fn fixture() {}"),
                ("src/wëird name.txt", "data", b"fixture data"),
            ],
        );
        let toolchain = bundle(
            "toolchain",
            &[
                ("bin/cargo", "executable", b"pinned-cargo"),
                ("bin/rustc", "executable", b"pinned-rustc"),
            ],
        );
        let dependencies = bundle(
            "dependencies",
            &[
                (
                    "registry/cache/local/harw-fixture-0.1.0.crate",
                    "data",
                    b"pinned dependency",
                ),
                ("registry/index/local/config.json", "data", b"{}"),
            ],
        );
        let path = root.join("pinned");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let source_digest = ContentDigest::of(&source);
        let toolchain_digest = ContentDigest::of(&toolchain);
        let dependencies_digest = ContentDigest::of(&dependencies);
        for (role, digest, bytes) in [
            ("source", source_digest, source),
            ("toolchain", toolchain_digest, toolchain),
            ("dependencies", dependencies_digest, dependencies),
        ] {
            let file = path.join(format!("{role}-{digest}"));
            fs::write(&file, bytes).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        PinnedCompileInputs::load_reviewed(
            &path,
            source_digest,
            toolchain_digest,
            Some(dependencies_digest),
            super::super::CompileLimits::default(),
        )
        .unwrap()
    }

    fn root() -> tempfile::TempDir {
        let parent = fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = tempfile::tempdir_in(parent).unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    #[test]
    fn compile_attempt_stages_exact_bytes_and_never_reuses_a_directory() {
        let root = root();
        let inputs = inputs(root.path());
        let id = AttemptId::new("compile-attempt").unwrap();
        let stage = MaterializedCompile::create(root.path(), &id, &inputs).unwrap();
        stage.verify(&inputs).unwrap();
        assert_eq!(
            fs::read(
                stage
                    .path()
                    .join("output/cargo-home/registry/cache/local/harw-fixture-0.1.0.crate")
            )
            .unwrap(),
            b"pinned dependency"
        );
        assert_eq!(
            fs::read(stage.path().join("source/Cargo.lock")).unwrap(),
            b"pinned-lock"
        );
        assert_eq!(
            fs::metadata(stage.path().join("source/Cargo.lock"))
                .unwrap()
                .mode()
                & 0o7777,
            0o400
        );
        assert_eq!(
            fs::metadata(stage.path().join("toolchain/bin/cargo"))
                .unwrap()
                .mode()
                & 0o7777,
            0o500
        );
        assert!(MaterializedCompile::create(root.path(), &id, &inputs).is_err());
        assert!(
            MaterializedCompile::create(root.path(), &AttemptId::new("..").unwrap(), &inputs)
                .is_err()
        );
    }

    #[test]
    fn compile_attempt_rejects_replaced_links_bytes_and_unplanned_entries() {
        let root = root();
        let inputs = inputs(root.path());
        let id = AttemptId::new("compile-attempt").unwrap();
        let stage = MaterializedCompile::create(root.path(), &id, &inputs).unwrap();
        let source = stage.path().join("source");
        let cargo = source.join("Cargo.lock");
        let extra = source.join("extra");
        fs::write(&extra, b"unplanned").unwrap();
        assert!(stage.verify(&inputs).is_err());
        fs::remove_file(&extra).unwrap();
        fs::hard_link(&cargo, root.path().join("outside")).unwrap();
        assert!(stage.verify(&inputs).is_err());
        fs::remove_file(root.path().join("outside")).unwrap();
        let pinned = fs::read(&cargo).unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&cargo, vec![b'x'; pinned.len()]).unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(stage.verify(&inputs).is_err());
        fs::remove_file(&cargo).unwrap();
        let outside = root.path().join("outside");
        fs::write(&outside, pinned).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o400)).unwrap();
        symlink(&outside, cargo).unwrap();
        assert!(stage.verify(&inputs).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"pinned-lock");
    }

    #[test]
    fn compile_attempt_rejects_directory_alias_and_renamed_parent() {
        let root = root();
        let inputs = inputs(root.path());
        let parent = root.path().join("private");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        let alias = root.path().join("alias");
        symlink(&parent, &alias).unwrap();
        let id = AttemptId::new("compile-attempt").unwrap();
        assert!(MaterializedCompile::create(&alias, &id, &inputs).is_err());
        let stage = MaterializedCompile::create(&parent, &id, &inputs).unwrap();
        let moved = root.path().join("moved");
        fs::rename(&parent, &moved).unwrap();
        symlink(&moved, &parent).unwrap();
        assert!(stage.verify(&inputs).is_err());
    }

    #[test]
    fn compile_attempt_reads_only_a_bounded_original_output() {
        let root = root();
        let inputs = inputs(root.path());
        let id = AttemptId::new("compile-attempt").unwrap();
        let stage = MaterializedCompile::create(root.path(), &id, &inputs).unwrap();
        let output = stage.path().join(OUTPUT).join("target");
        fs::create_dir(&output).unwrap();
        let artifact = output.join("fixture");
        fs::write(&artifact, b"\x7fELF fixture").unwrap();
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o755)).unwrap();
        let reopened = MaterializedCompile::reopen(root.path(), &id).unwrap();
        let path = Path::new("target/fixture");
        let read = |file: &mut dyn Read, _: u64| {
            let mut output = Vec::new();
            file.read_to_end(&mut output)?;
            Ok(output)
        };
        assert_eq!(
            reopened.read_artifact(path, 16, read).unwrap(),
            b"\x7fELF fixture"
        );
        assert!(reopened.read_artifact(path, 4, read).is_err());
        fs::hard_link(&artifact, output.join("other")).unwrap();
        assert!(reopened.read_artifact(path, 16, read).is_err());
        fs::remove_file(artifact).unwrap();
        symlink(output.join("other"), output.join("fixture")).unwrap();
        assert!(reopened.read_artifact(path, 16, read).is_err());
    }

    #[test]
    fn compile_attempt_rejects_modified_large_input_descriptor() {
        let root = root();
        let inputs = inputs(root.path());
        let source = root
            .path()
            .join("pinned")
            .join(format!("source-{}", inputs.source_digest));
        fs::write(&source, b"different owner-store contents").unwrap();
        let id = AttemptId::new("compile-attempt").unwrap();
        assert!(MaterializedCompile::create(root.path(), &id, &inputs).is_err());
    }
}
