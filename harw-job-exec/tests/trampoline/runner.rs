//! Optional, compile-time-only relocation for isolated integration-test guests.
//! The production launcher and ordinary Cargo invocation remain unchanged.

use std::{
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

use super::{TestResult, ctx, fail};

const BUILT: &str = env!("CARGO_BIN_EXE_harw-job-exec");
const COMPILED_ROOT: Option<&str> = option_env!("HARW_JOB_EXEC_TEST_TARGET_DIR");

pub(super) struct Paths {
    pub(super) program: PathBuf,
    pub(super) scratch: PathBuf,
}

fn profile(program: &Path) -> TestResult<&str> {
    let name = program
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str());
    match name {
        Some(value @ ("debug" | "release"))
            if program.file_name() == Some(std::ffi::OsStr::new("harw-job-exec")) =>
        {
            Ok(value)
        }
        _ => fail("guest relocation requires an ordinary debug or release launcher".into()),
    }
}

fn trusted_base(path: &Path) -> bool {
    path.is_absolute()
        && path.parent().is_some_and(|parent| parent != Path::new("/"))
        && !path.starts_with("/tmp")
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

pub(super) fn paths() -> TestResult<Paths> {
    let Some(base) = COMPILED_ROOT else {
        return Ok(Paths {
            program: PathBuf::from(BUILT),
            scratch: PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
        });
    };
    let base = Path::new(base);
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || rustix::process::getuid().as_raw() != uid || !trusted_base(base) {
        return fail(
            "expected an unprivileged guest and a fixed absolute test root outside /tmp".into(),
        );
    }
    let directory = base.join(profile(Path::new(BUILT))?);
    let parents = directory.ancestors().collect::<Vec<_>>();
    for parent in parents.into_iter().rev() {
        let meta = fs::symlink_metadata(parent).map_err(ctx("guest test directory"))?;
        if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return fail("guest test launcher requires protected root-owned directories".into());
        }
    }
    let program = directory.join("harw-job-exec");
    let meta = fs::symlink_metadata(&program).map_err(ctx("guest test launcher"))?;
    if !meta.is_file()
        || meta.uid() != 0
        || meta.mode() & 0o6022 != 0
        || meta.mode() & 0o111 == 0
        || meta.len() == 0
        || meta.nlink() != 1
    {
        return fail(
            "guest test launcher must be a protected, executable root-owned regular file".into(),
        );
    }
    let scratch = base.join("tmp");
    let meta = fs::symlink_metadata(&scratch).map_err(ctx("guest test scratch"))?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
        return fail("guest scratch must be a private directory owned by the test user".into());
    }
    Ok(Paths { program, scratch })
}

pub(super) fn require_guest() -> TestResult {
    if COMPILED_ROOT.is_none()
        || std::env::var("HARW_JOB_EXEC_GUEST_LANDLOCK").as_deref() != Ok("1")
    {
        return fail(
            "requires compile-time guest relocation and explicit guest Landlock exercise".into(),
        );
    }
    paths()?;
    Ok(())
}

#[test]
fn relocation_rejects_untrusted_paths_and_unknown_profiles() {
    for invalid in [
        "/",
        "/opt",
        "relative/path",
        "/tmp/sub",
        "/opt/../tmp/bad",
        "/opt/./suite",
        "/opt//suite",
    ] {
        assert!(!trusted_base(Path::new(invalid)));
    }
    assert!(trusted_base(Path::new("/opt/guest-fixture")));
    assert_eq!(
        profile(Path::new("/output/debug/harw-job-exec")).ok(),
        Some("debug")
    );
    assert_eq!(
        profile(Path::new("/output/release/harw-job-exec")).ok(),
        Some("release")
    );
    assert!(profile(Path::new("/output/release/other")).is_err());
    assert!(profile(Path::new("/output/custom/harw-job-exec")).is_err());
}
