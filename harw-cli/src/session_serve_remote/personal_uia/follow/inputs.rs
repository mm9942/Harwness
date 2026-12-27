//! Short-lived, shared change detection for one mounted profile selection.
//! Selection and destination authorization still run against the actual config.

use std::{
    fs, io,
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use rustix::fs::inotify::{self, WatchFlags};

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    ctime: i64,
    nanos: i64,
    len: u64,
}

fn stamp(path: &Path) -> Result<Option<Stamp>, HostError> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() || info.is_dir() => Ok(Some(Stamp {
            dev: info.dev(),
            ino: info.ino(),
            ctime: info.ctime(),
            nanos: info.ctime_nsec(),
            len: info.len(),
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(HostError::Revoked),
    }
}

struct Sources {
    events: OwnedFd,
    files: Vec<(PathBuf, Option<Stamp>)>,
}

impl Sources {
    fn new() -> Result<Self, HostError> {
        let flags = inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC;
        Ok(Self {
            events: inotify::init(flags).map_err(|_| HostError::Revoked)?,
            files: Vec::new(),
        })
    }

    fn watch(&self, path: &Path, directory: bool) -> Result<(), HostError> {
        let mut flags = WatchFlags::MODIFY
            | WatchFlags::ATTRIB
            | WatchFlags::MOVE_SELF
            | WatchFlags::DELETE_SELF;
        if directory {
            flags |= WatchFlags::ONLYDIR
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO;
        }
        inotify::add_watch(&self.events, path, flags).map_err(|_| HostError::Revoked)?;
        Ok(())
    }

    fn track(&mut self, path: PathBuf, directory: bool) -> Result<bool, HostError> {
        let before = stamp(&path)?;
        let exists = before.is_some();
        if exists {
            self.watch(&path, directory)?;
        }
        // An absent layer or file becoming present also changes the selection.
        self.files.push((path, before));
        Ok(exists)
    }

    fn layer(&mut self, layer: &Path) -> Result<(), HostError> {
        for file in ["config.toml", "auth.toml", ".env", "model-prefs.toml"] {
            self.track(layer.join(file), false)?;
        }
        for directory in ["providers", "models"] {
            let path = layer.join(directory);
            if !self.track(path.clone(), true)? {
                continue;
            }
            // Discovery keys *every* flat TOML document by its declared name/id.
            // A directory watch includes edits to existing children, even when
            // an unrelated file acquires the selected ID. For hard links, also
            // watch the inode so writes through other parents cannot evade it.
            for entry in fs::read_dir(path)? {
                let path = entry?.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
                    continue;
                }
                let metadata = fs::symlink_metadata(&path)?;
                if !metadata.is_file() {
                    return Err(HostError::Revoked);
                }
                if metadata.nlink() > 1 {
                    self.watch(&path, false)?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Inputs(Arc<Snapshot>);

struct Snapshot {
    profile_name: String,
    files: Vec<(PathBuf, Option<Stamp>)>,
    // Reading consumes events. All clones of the original turn must remember
    // a change even after restoration of identical bytes or a slot refresh.
    events: Mutex<Option<OwnedFd>>,
}

impl Inputs {
    pub(super) fn read(
        home: &Path,
        profile: &Path,
        record: &PersonalUiaRecord,
    ) -> Result<Self, HostError> {
        record.profile_policy.as_ref().ok_or(HostError::Revoked)?;
        Self::capture(home, profile)
    }

    fn capture(home: &Path, profile: &Path) -> Result<Self, HostError> {
        let mut sources = Sources::new()?;
        sources.track(harw_home::active_profile_path(home), false)?;
        sources.track(home.join(harw_home::trust::TRUST_STORE_FILE), false)?;
        let profile_name = harw_home::active_profile_name(home);
        if harw_home::profile_dir(home, &profile_name).map_err(|_| HostError::Revoked)? != profile {
            return Err(HostError::Revoked);
        }
        // ProcessorRoutePolicy uses the profile itself as the working directory.
        // Follow the same trusted layers and project settings choice as
        // harw_runtime::load_config_for_profile. Never derive paths from IDs.
        let report =
            harw_home::paths::config_layers_report_at_profile(home, &profile_name, profile)
                .map_err(|_| HostError::Revoked)?;
        for layer in &report.layers {
            sources.layer(layer)?;
        }
        let base = harw_config::discover_config_with_restricted(
            &report.layers,
            report.untrusted_repo.as_deref(),
        )
        .map_err(|_| HostError::Revoked)?;
        let markers = base
            .harness
            .project_root_markers
            .as_deref()
            .unwrap_or_default();
        let project =
            harw_home::discover_project(profile, markers).map_err(|_| HostError::Revoked)?;
        let settings = harw_home::project_settings_dir(
            home,
            &profile_name,
            &harw_home::project_key(&project.root),
        )
        .map_err(|_| HostError::Revoked)?;
        let present = sources.track(settings.join("settings.toml"), false)?;
        if present || settings.join("config.toml").is_file() {
            sources.layer(&settings)?;
        } else {
            sources.track(settings.join("config.toml"), false)?;
        }
        let snapshot = Self(Arc::new(Snapshot {
            profile_name,
            files: sources.files,
            events: Mutex::new(Some(sources.events)),
        }));
        if !snapshot.current(home) {
            return Err(HostError::Revoked);
        }
        Ok(snapshot)
    }

    /// Only a small set of layer paths and one nonblocking queue read. No
    /// catalog traversal, config parsing or credential lookup on this path.
    pub(super) fn current(&self, home: &Path) -> bool {
        let same = self.0.profile_name == harw_home::active_profile_name(home)
            && self
                .0
                .files
                .iter()
                .all(|(path, original)| stamp(path).is_ok_and(|new| &new == original));
        let Ok(mut events) = self.0.events.lock() else {
            return false;
        };
        let Some(watch) = events.as_ref() else {
            return false;
        };
        let mut buffer = [MaybeUninit::uninit(); 512];
        if same
            && matches!(
                inotify::Reader::new(watch, &mut buffer).next(),
                Err(rustix::io::Errno::AGAIN)
            )
        {
            return true;
        }
        // Includes queue overflow, removed watches and any other read error.
        *events = None;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn profile(home: &Path) -> TestResult<PathBuf> {
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
        fs::create_dir_all(&profile)?;
        fs::write(
            profile.join("config.toml"),
            "uia_provider = 'approved'\nuia_model = 'vendor/model'\n",
        )?;
        Ok(profile)
    }

    fn populate(layer: &Path) -> TestResult<[PathBuf; 2]> {
        fs::create_dir_all(layer.join("providers"))?;
        fs::create_dir_all(layer.join("models"))?;
        let provider = layer.join("providers/other-filename.toml");
        let model = layer.join("models/nested-id.toml");
        fs::write(
            &provider,
            "name = 'approved'\napi = 'openai-chat'\nbase_url = 'http://127.0.0.1:31001/v1'\nauth_header = 'none'\n",
        )?;
        fs::write(
            &model,
            "id = 'vendor/model'\nprovider = 'approved'\ncontext_window = 32768\n",
        )?;
        Ok([provider, model])
    }

    #[test]
    fn in_place_edits_to_arbitrarily_named_documents_invalidate_every_clone() -> TestResult {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let profile = profile(home)?;
        let project = harw_home::discover_project(&profile, &[])?;
        let settings = harw_home::project_settings_dir(
            home,
            &harw_home::active_profile_name(home),
            &harw_home::project_key(&project.root),
        )?;
        let initial = Inputs::capture(home, &profile)?;
        fs::create_dir_all(&settings)?;
        fs::write(settings.join("settings.toml"), "")?;
        assert!(!initial.current(home));

        for layer in [home, &profile, &settings] {
            for path in populate(layer)? {
                let captured = Inputs::capture(home, &profile)?;
                let other = captured.clone();
                let original = fs::read_to_string(&path)?;
                let changed = original.replace("31001", "31002").replace("32768", "65536");
                assert_ne!(original, changed);
                let inode = fs::metadata(&path)?.ino();
                let parent = path.parent().ok_or("missing catalog directory")?;
                let before = stamp(parent)?;
                assert!(captured.current(home) && other.current(home));
                fs::write(&path, changed)?;
                fs::write(&path, original)?;
                assert_eq!(fs::metadata(&path)?.ino(), inode);
                assert!(stamp(parent)? == before);
                assert!(!other.current(home));
                assert!(!captured.current(home));
                assert!(Inputs::capture(home, &profile)?.current(home));
                assert!(!other.current(home));
            }
        }
        Ok(())
    }

    #[test]
    fn replacement_and_writes_through_another_parent_retire_the_old_snapshot() -> TestResult {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let profile = profile(home)?;
        let [provider, model] = populate(&profile)?;
        let alias = home.join("another-link");
        fs::hard_link(&provider, &alias)?;
        let captured = Inputs::capture(home, &profile)?;
        fs::write(&alias, fs::read(&provider)?)?;
        assert!(!captured.current(home));

        let captured = Inputs::capture(home, &profile)?;
        let saved = home.join("moved");
        fs::rename(&model, &saved)?;
        fs::rename(&saved, &model)?;
        assert!(!captured.current(home));

        let captured = Inputs::capture(home, &profile)?;
        let next = profile.join("config.toml.pending");
        fs::write(&next, fs::read(profile.join("config.toml"))?)?;
        fs::rename(&next, profile.join("config.toml"))?;
        assert!(!captured.current(home));
        Ok(())
    }

    #[test]
    fn creating_editing_and_removing_model_preferences_retires_the_snapshot() -> TestResult {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let profile = profile(home)?;
        for layer in [home, &profile] {
            let path = layer.join("model-prefs.toml");

            let captured = Inputs::capture(home, &profile)?;
            assert!(captured.current(home));
            fs::write(&path, "version = 1\n")?;
            assert!(!captured.current(home));

            let captured = Inputs::capture(home, &profile)?;
            assert!(captured.current(home));
            fs::write(&path, "version = 1\n")?;
            assert!(!captured.current(home));

            let captured = Inputs::capture(home, &profile)?;
            assert!(captured.current(home));
            fs::remove_file(&path)?;
            assert!(!captured.current(home));
        }
        Ok(())
    }
}
