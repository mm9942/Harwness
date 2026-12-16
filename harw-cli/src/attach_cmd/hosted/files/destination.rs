//! One explicit local download. Only a verified whole file may get its name.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, mkdir_at, open_beneath, open_dir_at,
    open_dir_nofollow, same_file_at, unlink_at,
};
use harw_tui::hosted::valid_cloud_download_name;
use rustix::fs::{AtFlags, linkat};

const DIR: &str = "cloud-file-downloads";

pub(super) fn path(home: &Path, profile: &str, basename: &str) -> io::Result<PathBuf> {
    if !valid_cloud_download_name(basename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Enter one valid download filename.",
        ));
    }
    let profile = harw_home::profile_dir(home, profile).map_err(io::Error::other)?;
    Ok(profile.join(DIR).join(basename))
}

fn profile_dir(home: &Path, profile: &str) -> io::Result<File> {
    let home = File::from(open_dir_nofollow(home)?);
    ensure_owned_directory(&home)?;
    let profiles = open_dir_at(home.as_fd(), Path::new("profiles"))?;
    ensure_owned_directory(&profiles)?;
    let selected = open_dir_at(profiles.as_fd(), Path::new(profile))?;
    ensure_owned_directory(&selected)?;
    Ok(selected)
}

pub(super) struct Stage {
    home: PathBuf,
    profile: String,
    path: PathBuf,
    dir: File,
    file: File,
    temporary: String,
    basename: String,
    synchronized: bool,
    published: bool,
}

impl Stage {
    pub(super) fn new(home: &Path, profile: &str, basename: &str) -> io::Result<Self> {
        let path = path(home, profile, basename)?;
        let parent = profile_dir(home, profile)?;
        mkdir_at(parent.as_fd(), Path::new(DIR), 0o700)?;
        let dir = open_dir_at(parent.as_fd(), Path::new(DIR))?;
        private(&dir)?;
        parent.sync_all()?;
        let temporary = format!(".download-{}", harw_types::SessionId::new().as_str());
        let file = open_beneath(
            dir.as_fd(),
            Path::new(&temporary),
            OpenMode::write_create_new(0o600),
        )?;
        Ok(Self {
            home: home.to_owned(),
            profile: profile.to_owned(),
            path,
            dir,
            file,
            temporary,
            basename: basename.to_owned(),
            synchronized: false,
            published: false,
        })
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.synchronized = false;
        self.file.write_all(bytes)
    }

    pub(super) fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()?;
        self.synchronized = true;
        Ok(())
    }

    pub(super) fn publish(&mut self) -> io::Result<()> {
        let parent = profile_dir(&self.home, &self.profile)?;
        private(&self.dir)?;
        ensure_private_regular(&self.file)?;
        if !self.synchronized
            || self.published
            || !same_file_at(parent.as_fd(), Path::new(DIR), &self.dir)?
            || !same_file_at(self.dir.as_fd(), Path::new(&self.temporary), &self.file)?
            || self.file.metadata()?.nlink() != 1
        {
            return Err(io::Error::other("The local download destination changed."));
        }
        linkat(
            self.dir.as_fd(),
            self.temporary.as_str(),
            self.dir.as_fd(),
            self.basename.as_str(),
            AtFlags::empty(),
        )?;
        self.published = true;
        Ok(())
    }

    pub(super) fn finish(self) -> io::Result<String> {
        if !self.published {
            return Err(io::Error::other("The download was not published."));
        }
        let location = self.path.display().to_string();
        let cleanup = self.remove_staging();
        let durable = self.dir.sync_all();
        if let Err(error) = cleanup.and(durable) {
            return Err(io::Error::other(format!(
                "The file is visible at {location}; local cleanup or durability could not be confirmed ({error})."
            )));
        }
        Ok(location)
    }

    fn remove_staging(&self) -> io::Result<()> {
        if same_file_at(self.dir.as_fd(), Path::new(&self.temporary), &self.file)? {
            unlink_at(self.dir.as_fd(), Path::new(&self.temporary))?;
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.remove_staging();
    }
}

fn private(dir: &File) -> io::Result<()> {
    ensure_owned_directory(dir)?;
    if dir.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::other("The download directory must be private."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> io::Result<tempfile::TempDir> {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join("profiles/operator"))?;
        Ok(home)
    }

    #[test]
    fn cloud_files_download_is_private_atomic_and_does_not_replace_an_existing_name()
    -> io::Result<()> {
        let home = home()?;
        let path = path(home.path(), "operator", "receipt.txt")?;
        let mut stage = Stage::new(home.path(), "operator", "receipt.txt")?;
        stage.write(b"verified file")?;
        assert!(stage.publish().is_err());
        stage.sync()?;
        assert!(!path.exists());
        stage.publish()?;
        assert_eq!(stage.finish()?, path.display().to_string());
        assert_eq!(std::fs::read(&path)?, b"verified file");
        assert_eq!(std::fs::metadata(&path)?.mode() & 0o777, 0o600);

        let mut other = Stage::new(home.path(), "operator", "receipt.txt")?;
        other.write(b"different")?;
        other.sync()?;
        assert_eq!(
            other
                .publish()
                .err()
                .ok_or_else(|| io::Error::other("unexpected overwrite"))?
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(other);
        assert_eq!(std::fs::read(&path)?, b"verified file");
        assert_eq!(
            std::fs::read_dir(
                path.parent()
                    .ok_or_else(|| io::Error::other("missing parent"))?
            )?
            .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn cloud_files_cancellation_or_local_destination_switch_never_publishes_staging()
    -> io::Result<()> {
        let home = home()?;
        let folder = home.path().join("profiles/operator").join(DIR);
        {
            let mut stage = Stage::new(home.path(), "operator", "cancelled")?;
            stage.write(b"partial bytes")?;
        }
        assert_eq!(std::fs::read_dir(&folder)?.count(), 0);
        let mut stage = Stage::new(home.path(), "operator", "stale")?;
        stage.write(b"staged file")?;
        stage.sync()?;
        let relocated = folder.with_extension("retired");
        std::fs::rename(&folder, &relocated)?;
        std::fs::create_dir(&folder)?;
        assert!(stage.publish().is_err());
        drop(stage);
        assert_eq!(std::fs::read_dir(&folder)?.count(), 0);
        assert_eq!(std::fs::read_dir(&relocated)?.count(), 0);
        Ok(())
    }

    #[test]
    fn cloud_files_refuse_an_escape_or_symlink_for_directory_and_filename() -> io::Result<()> {
        let home = home()?;
        let outside = tempfile::tempdir()?;
        let outside_file = outside.path().join("target");
        std::fs::write(&outside_file, b"unrelated file")?;
        assert!(Stage::new(home.path(), "operator", "../target").is_err());
        let folder = home.path().join("profiles/operator").join(DIR);
        std::os::unix::fs::symlink(outside.path(), &folder)?;
        assert!(Stage::new(home.path(), "operator", "target").is_err());
        std::fs::remove_file(&folder)?;
        let mut stage = Stage::new(home.path(), "operator", "target")?;
        stage.write(b"verified bytes")?;
        stage.sync()?;
        std::os::unix::fs::symlink(&outside_file, folder.join("target"))?;
        assert!(stage.publish().is_err());
        assert_eq!(std::fs::read(outside_file)?, b"unrelated file");
        Ok(())
    }
}
