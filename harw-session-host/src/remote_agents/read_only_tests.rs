use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use super::*;

#[test]
fn read_only_exports_reject_escape_links_and_hidden_paths() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let directory = File::from(harw_fsutil::open_dir_nofollow(tmp.path())?);
    fs::write(tmp.path().join("visible.txt"), "exported")?;
    fs::write(tmp.path().join(".private"), "never export")?;
    symlink(".private", tmp.path().join("symlink.txt"))?;
    fs::hard_link(tmp.path().join(".private"), tmp.path().join("hardlink.txt"))?;
    let fd = export_entry(&directory, Path::new("visible.txt"))?;
    assert_eq!(read_export(&fd, &|| true)?["text"], "exported");
    for path in [
        ".private",
        "symlink.txt",
        "hardlink.txt",
        "../private",
        "/root",
    ] {
        assert!(
            export_entry(&directory, Path::new(path))
                .and_then(|fd| read_export(&fd, &|| true))
                .is_err(),
            "allowed {path}"
        );
    }
    let entries = list_export(&directory, &|| true)?;
    assert_eq!(entries["entries"], serde_json::json!(["visible.txt"]));
    Ok(())
}

#[test]
fn export_checks_live_effect_authority_before_open_and_between_reads()
-> Result<(), Box<dyn std::error::Error>> {
    use std::cell::Cell;

    let tmp = tempfile::tempdir()?;
    let directory = File::from(harw_fsutil::open_dir_nofollow(tmp.path())?);
    fs::write(tmp.path().join("visible.txt"), vec![b'x'; 8192])?;
    let fd = export_entry(&directory, Path::new("visible.txt"))?;
    assert!(read_export(&fd, &|| false).is_err());
    assert!(list_export(&directory, &|| false).is_err());
    let remaining_checks = Cell::new(2usize);
    let retires_after_first_read = || {
        let remaining = remaining_checks.get();
        remaining_checks.set(remaining.saturating_sub(1));
        remaining != 0
    };
    assert!(read_export(&fd, &retires_after_first_read).is_err());
    let remaining_checks = Cell::new(3usize);
    let retires_during_listing = || {
        let remaining = remaining_checks.get();
        remaining_checks.set(remaining.saturating_sub(1));
        remaining != 0
    };
    assert!(list_export(&directory, &retires_during_listing).is_err());
    Ok(())
}
