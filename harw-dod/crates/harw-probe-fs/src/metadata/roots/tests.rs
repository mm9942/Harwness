use super::*;
use rustix::fs::inotify::CreateFlags;
use std::os::unix::fs::symlink;

fn queue() -> io::Result<OwnedFd> {
    Ok(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?)
}

#[test]
fn selection_is_explicit_bounded_and_only_retains_directory_paths() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let fd = queue()?;
    let mut paths = Vec::new();
    for index in 0..=MAX_ROOTS {
        let path = temp.path().join(index.to_string());
        std::fs::create_dir(&path)?;
        paths.push(path);
    }
    assert!(Roots::attach(&fd, &[]).is_err());
    assert!(Roots::attach(&fd, &paths).is_err());
    paths.truncate(MAX_ROOTS);
    let roots = Roots::attach(&fd, &paths)?;
    assert_eq!(roots.watches.len(), MAX_ROOTS);
    assert!(roots.current());
    assert!(roots.lookup(-1).is_err());
    for (&watch, root) in &roots.watches {
        assert!(fs::fcntl_getfl(&root.pin)?.contains(OFlags::PATH));
        assert_eq!(roots.lookup(watch)?, root.path.as_path());
        assert!(paths.contains(&root.path));
    }
    Ok(())
}

#[test]
fn aliases_symlinks_missing_and_non_directories_are_rejected() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let parent = temp.path().join("parent");
    let root = parent.join("watched");
    std::fs::create_dir_all(&root)?;
    let alias = temp.path().join("alias");
    symlink(&parent, &alias)?;
    let regular = temp.path().join("empty");
    std::fs::write(&regular, [])?;
    let fd = queue()?;
    for path in [
        PathBuf::from("/"),
        PathBuf::from("relative"),
        parent.join("./watched"),
        parent.join("watched/"),
        parent.join("watched/../watched"),
        parent.join("absent"),
        alias.join("watched"),
        alias,
        regular,
    ] {
        assert!(Roots::attach(&fd, &[path]).is_err());
    }
    assert!(Roots::attach(&fd, &[root.clone(), root.clone()]).is_err());
    assert!(Roots::attach(&fd, &[root])?.current());
    Ok(())
}

#[test]
fn a_reparented_original_inode_loses_its_path_authority() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let parent = temp.path().join("original");
    let root = parent.join("watched");
    std::fs::create_dir_all(&root)?;
    let fd = queue()?;
    let roots = Roots::attach(&fd, std::slice::from_ref(&root))?;
    let watch = *roots.watches.keys().next().ok_or_else(stale)?;
    let moved = temp.path().join("moved");
    std::fs::rename(&parent, &moved)?;
    std::fs::create_dir(&parent)?;
    std::fs::rename(moved.join("watched"), &root)?;
    assert!(!roots.current());
    assert!(roots.lookup(watch).is_err());
    Ok(())
}

#[test]
fn setup_failure_releases_only_the_watches_it_created() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let first = temp.path().join("first");
    let busy = temp.path().join("busy");
    std::fs::create_dir(&first)?;
    std::fs::create_dir(&busy)?;
    let fd = queue()?;
    let original = Roots::attach(&fd, std::slice::from_ref(&busy))?;
    let watch = *original.watches.keys().next().ok_or_else(stale)?;
    assert!(Roots::attach(&fd, &[first.clone(), busy]).is_err());
    inotify::remove_watch(&fd, watch)?;
    assert!(Roots::attach(&fd, &[first])?.current());
    Ok(())
}
