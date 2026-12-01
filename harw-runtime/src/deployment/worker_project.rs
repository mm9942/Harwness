#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_and_nonrelative_paths_are_refused_in_the_export_policy() {
        for path in [
            "../outside",
            "/absolute",
            "a//b",
            "a/./b",
            "dir/.env",
            ".git/config",
            "private/auth.toml",
            "host.pem",
            "providers/acme.toml",
        ] {
            assert!(validate_relative(path).is_err(), "{path}");
        }
        assert!(validate_relative("docs/start.txt").is_ok());
    }

    #[test]
    fn pinned_snapshot_refuses_symlinks_and_source_replacement() -> TestResult {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("source");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("allowed.txt"), b"original")?;
        std::fs::write(temp.path().join("outside.txt"), b"not exported")?;
        symlink(temp.path().join("outside.txt"), root.join("alias.txt"))?;
        let pin = open_root(&root)?;
        let metadata = pin.metadata()?;
        assert!(open_source(&pin, "alias.txt", metadata.dev()).is_err());
        let file = open_source(&pin, "allowed.txt", metadata.dev())?;
        let original = FileEpoch::read(&file)?;
        std::fs::rename(root.join("allowed.txt"), root.join("old.txt"))?;
        std::fs::write(root.join("allowed.txt"), b"replacement")?;
        assert!(check_source_epoch(&pin, "allowed.txt", &original, metadata.dev()).is_err());
        std::fs::rename(&root, temp.path().join("old-source"))?;
        std::fs::create_dir(&root)?;
        assert!(check_root_epoch(&root, &pin).is_err());
        Ok(())
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;
}
