use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use tempfile::TempDir;

const EXPECTED: &[u8] = b"{\"schema\":1}";

fn private(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn prepared() -> Result<(TempDir, Artifact)> {
    let owner = tempfile::tempdir()?;
    let directory = owner.path().canonicalize()?.join("job");
    private(&directory)?;
    let root = open_private(&directory)?;
    let artifact = Artifact::prepare(directory, root, EXPECTED)?;
    artifact.verify_bytes(EXPECTED)?;
    Ok((owner, artifact))
}

#[test]
fn replacing_a_directory_cannot_reuse_the_same_input_inode() -> Result<()> {
    for name in ["input", "plans", "jobs"] {
        let (_owner, artifact) = prepared()?;
        let path = artifact.directory.join(name);
        let moved = artifact.directory.join("original");
        fs::rename(&path, &moved)?;
        private(&path)?;
        if name == "input" {
            fs::rename(moved.join(INPUT), path.join(INPUT))?;
            assert!(same_file_at(
                std::os::fd::AsFd::as_fd(&open_private(&path)?),
                Path::new(INPUT),
                &artifact.original,
            )?);
        }
        assert!(artifact.verify_bytes(EXPECTED).is_err());
    }
    Ok(())
}

#[test]
fn replacing_the_job_root_with_its_original_children_is_refused() -> Result<()> {
    let (_owner, artifact) = prepared()?;
    let old = artifact.directory.with_file_name("original");
    fs::rename(&artifact.directory, &old)?;
    private(&artifact.directory)?;
    for name in ["input", "plans", "jobs"] {
        fs::rename(old.join(name), artifact.directory.join(name))?;
    }
    assert!(artifact.verify_bytes(EXPECTED).is_err());
    Ok(())
}

#[test]
fn cleanup_never_removes_an_identical_replacement_document() -> Result<()> {
    let (_owner, artifact) = prepared()?;
    let input = artifact.directory.join("input").join(INPUT);
    fs::remove_file(&input)?;
    fs::write(&input, EXPECTED)?;
    fs::set_permissions(&input, fs::Permissions::from_mode(0o400))?;
    assert!(artifact.verify_bytes(EXPECTED).is_err());
    drop(artifact);
    assert_eq!(fs::read(input)?, EXPECTED);
    Ok(())
}

#[test]
fn unexpected_files_or_content_prevent_launch() -> Result<()> {
    let (_owner, artifact) = prepared()?;
    assert!(artifact.verify_bytes(b"{}").is_err());
    fs::write(artifact.directory.join("input/second"), EXPECTED)?;
    assert!(artifact.verify_bytes(EXPECTED).is_err());
    Ok(())
}

#[test]
fn only_a_document_older_than_every_job_is_discarded() -> Result<()> {
    let owner = tempfile::tempdir()?;
    let path = owner.path().canonicalize()?;
    let remote = File::open(&path)?;
    assert!(discard_leftovers(&remote)?);
    for name in ["dod-analysis-old", "dod-analysis-fresh", "other-old"] {
        private(&path.join(name))?;
        private(&path.join(name).join("input"))?;
        let document = path.join(name).join("input").join(INPUT);
        fs::write(&document, EXPECTED)?;
        if name.ends_with("old") {
            let before = std::time::SystemTime::now()
                - std::time::Duration::from_secs(LEFTOVER_SECS as u64 + 60);
            File::options()
                .write(true)
                .open(&document)?
                .set_modified(before)?;
        }
    }
    private(&path.join("dod-analysis-empty"))?;
    // The young document can belong to a running job.
    assert!(!discard_leftovers(&remote)?);
    let left = |name: &str| path.join(name).join("input").join(INPUT).exists();
    assert!(!left("dod-analysis-old"));
    assert!(left("dod-analysis-fresh"));
    assert!(left("other-old"));

    // A link is neither followed nor removed.
    fs::remove_file(path.join("dod-analysis-fresh/input").join(INPUT))?;
    std::os::unix::fs::symlink(path.join("other-old"), path.join("dod-analysis-link"))?;
    assert!(!discard_leftovers(&remote)?);
    assert!(left("other-old"));
    Ok(())
}
