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
    assert_eq!(read_export(&fd)?["text"], "exported");
    for path in [
        ".private",
        "symlink.txt",
        "hardlink.txt",
        "../private",
        "/root",
    ] {
        assert!(
            export_entry(&directory, Path::new(path))
                .and_then(|fd| read_export(&fd))
                .is_err(),
            "allowed {path}"
        );
    }
    let entries = list_export(&directory, None)?;
    assert_eq!(entries["entries"], serde_json::json!(["visible.txt"]));
    Ok(())
}
