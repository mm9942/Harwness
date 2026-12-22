//! Protection entries that keep older versions out of isolated projects.
//!
//! `[memory] isolated_project = "<ProjectId>"` in the owner-side
//! `settings.toml` of a project makes a version refuse to start there if it
//! does not know the field. It is written for every known root of an isolated
//! project in every profile. The entry protects; it is never read to decide
//! whether a project is isolated.

use std::path::{Path, PathBuf};

use harw_fsutil::{AtomicWriteOptions, OpenMode, open_nofollow, write_atomic};
use toml::{Table, Value};

use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::profile_dir;
use crate::project::{project_key, project_settings_dir};
use crate::project_registry::{
    IsolationRefusal, PendingOperation, ProjectId, ProjectRecord, ProjectRegistry, RegistryState,
    checkouts, is_missing, private_dir_beneath, profile_names, read_capped, with_registry,
};

const SETTINGS_FILE: &str = "settings.toml";
const SECTION: &str = "memory";
const FIELD: &str = "isolated_project";
const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;

/// Writes missing protection entries of every isolated project into `profile`.
///
/// Called when a profile is created or opened, because a later profile has not
/// seen the creation of a project. Without a readable registry and without
/// isolated projects it does nothing and takes no lock.
///
/// Settings that already conflict with the entry are left alone: a version that
/// does not know the field does not start with them either.
///
/// # Returns
/// The files that were written.
///
/// # Errors
/// A file cannot be read or written, or the registry stays locked.
pub fn protect_profile(home: &Path, profile: &str) -> ProjectMemoryResult<Vec<PathBuf>> {
    let registry = match ProjectRegistry::load(home) {
        Ok(RegistryState::Present(registry)) if registry.has_isolated() => registry,
        Ok(_) | Err(ProjectMemoryError::RegistryDamaged { .. }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if registry.records().iter().all(|record| {
        known_roots(record).is_none_or(|roots| {
            roots
                .iter()
                .all(|root| is_protected(home, profile, root, &record.id))
        })
    }) {
        return Ok(Vec::new());
    }
    with_registry(home, |registry| {
        let mut written = Vec::new();
        for record in registry.records() {
            for root in known_roots(record).unwrap_or_default() {
                match write_entry(home, profile, &root, &record.id) {
                    Ok(path) => written.extend(path),
                    Err(ProjectMemoryError::SettingsConflict { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(written)
    })
}

/// Roots to protect outside an operation. `None` for ordinary projects and
/// during a relink, whose last step moves the settings and protects them.
fn known_roots(record: &ProjectRecord) -> Option<Vec<PathBuf>> {
    if !record.is_isolated() || matches!(record.pending, Some(PendingOperation::Relink { .. })) {
        return None;
    }
    let registered = |_| record.roots().map(Path::to_path_buf).collect();
    Some(protected_roots(record).unwrap_or_else(registered))
}

/// The registered folders and all current checkouts of the repository.
fn protected_roots(record: &ProjectRecord) -> ProjectMemoryResult<Vec<PathBuf>> {
    let mut roots: Vec<PathBuf> = record.roots().map(Path::to_path_buf).collect();
    if let Some(common_dir) = &record.git_common_dir {
        let found = checkouts(common_dir).map_err(|_| {
            ProjectMemoryError::IsolationRefused(IsolationRefusal::RepositoryUnverified {
                path: common_dir.clone(),
            })
        })?;
        for checkout in found {
            if !roots.contains(&checkout) {
                roots.push(checkout);
            }
        }
    }
    Ok(roots)
}

/// Protects every root of `record` in every profile. The caller holds the lock.
pub(crate) fn protect_record(home: &Path, record: &ProjectRecord) -> ProjectMemoryResult<()> {
    for root in protected_roots(record)? {
        protect_root(home, &root, &record.id)?;
    }
    Ok(())
}

/// Protects `root` in every profile. The caller holds the lock.
pub(crate) fn protect_root(home: &Path, root: &Path, id: &ProjectId) -> ProjectMemoryResult<()> {
    for profile in profile_names(home)? {
        write_entry(home, &profile, root, id)?;
    }
    Ok(())
}

/// Whether every root of `record` is protected in every profile.
pub(crate) fn is_record_protected(
    home: &Path,
    record: &ProjectRecord,
) -> ProjectMemoryResult<bool> {
    let roots = protected_roots(record)?;
    Ok(profile_names(home)?.iter().all(|profile| {
        roots
            .iter()
            .all(|root| is_protected(home, profile, root, &record.id))
    }))
}

fn is_protected(home: &Path, profile: &str, root: &Path, id: &ProjectId) -> bool {
    project_settings_dir(home, profile, &project_key(root))
        .is_ok_and(|directory| named_project(&directory).as_ref() == Some(id))
}

/// The project named by the protection entry of a settings directory.
pub(crate) fn named_project(directory: &Path) -> Option<ProjectId> {
    let text = read_text(&directory.join(SETTINGS_FILE)).ok()??;
    let table: Table = toml::from_str(&text).ok()?;
    table.get(SECTION)?.get(FIELD)?.as_str()?.parse().ok()
}

/// Whether a settings directory holds nothing but the protection entry of `id`.
pub(crate) fn is_only_protection(directory: &Path, id: &ProjectId) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return false };
        names.push(entry.file_name());
    }
    names == [SETTINGS_FILE]
        && read_text(&directory.join(SETTINGS_FILE))
            .is_ok_and(|text| text.as_deref() == Some(fresh_text(id).as_str()))
}

/// Settings directories of `profile`, as `<key>` and path.
pub(crate) fn settings_directories(
    home: &Path,
    profile: &str,
) -> ProjectMemoryResult<Vec<(String, PathBuf)>> {
    let projects = profile_dir(home, profile)?.join("projects");
    let entries = match std::fs::read_dir(&projects) {
        Ok(entries) => entries,
        Err(error) if is_missing(&error) => return Ok(Vec::new()),
        Err(error) => return Err(ProjectMemoryError::io(&projects, error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| ProjectMemoryError::io(&projects, error))?;
        if let Ok(key) = entry.file_name().into_string() {
            found.push((key, entry.path()));
        }
    }
    Ok(found)
}

/// Removes all protection entries of `id`, and settings that held nothing else.
pub(crate) fn remove_entries(home: &Path, id: &ProjectId) -> ProjectMemoryResult<()> {
    for profile in profile_names(home)? {
        for (_, directory) in settings_directories(home, &profile)? {
            let path = directory.join(SETTINGS_FILE);
            if named_project(&directory).as_ref() != Some(id) {
                continue;
            }
            if is_only_protection(&directory, id) {
                std::fs::remove_file(&path)
                    .and_then(|()| std::fs::remove_dir(&directory))
                    .map_err(|error| ProjectMemoryError::io(&path, error))?;
                continue;
            }
            let conflict = || ProjectMemoryError::SettingsConflict { path: path.clone() };
            let text = read_text(&path)?.ok_or_else(conflict)?;
            let updated = without_entry(&text, id).ok_or_else(conflict)?;
            write_text(&path, &updated)?;
        }
    }
    Ok(())
}

/// Adds the entry for one root in one profile; returns the file if it changed.
fn write_entry(
    home: &Path,
    profile: &str,
    root: &Path,
    id: &ProjectId,
) -> ProjectMemoryResult<Option<PathBuf>> {
    let key = project_key(root);
    let path = project_settings_dir(home, profile, &key)?.join(SETTINGS_FILE);
    let conflict = || ProjectMemoryError::SettingsConflict { path: path.clone() };
    let text = read_text(&path)?;
    let updated = match &text {
        None => fresh_text(id),
        Some(text) => {
            let table: Table = toml::from_str(text).map_err(|_| conflict())?;
            match table.get(SECTION).map(|section| section.get(FIELD)) {
                Some(Some(Value::String(named))) if named == id.as_str() => return Ok(None),
                Some(Some(_)) => return Err(conflict()),
                Some(None) | None => with_entry(text, &table, id).ok_or_else(conflict)?,
            }
        }
    };
    private_dir_beneath(&profile_dir(home, profile)?, &["projects", &key])?;
    write_text(&path, &updated)?;
    Ok(Some(path))
}

fn fresh_text(id: &ProjectId) -> String {
    format!("[{SECTION}]\n{}", entry_line(id))
}

fn entry_line(id: &ProjectId) -> String {
    format!("{FIELD} = \"{id}\"\n")
}

/// `text` with the entry added. Comments and layout stay as they are unless the
/// section has a form that only a new serialization can extend.
fn with_entry(text: &str, table: &Table, id: &ProjectId) -> Option<String> {
    let mut expected = table.clone();
    if !expected.contains_key(SECTION) {
        expected.insert(SECTION.to_owned(), Value::Table(Table::new()));
    }
    expected
        .get_mut(SECTION)?
        .as_table_mut()?
        .insert(FIELD.to_owned(), Value::String(id.to_string()));

    let mut edited = String::with_capacity(text.len() + 80);
    if table.contains_key(SECTION) {
        let mut added = false;
        for line in text.split_inclusive('\n') {
            edited.push_str(line);
            if !added && is_section_header(line) {
                if !line.ends_with('\n') {
                    edited.push('\n');
                }
                edited.push_str(&entry_line(id));
                added = true;
            }
        }
    } else {
        edited.push_str(text);
        if !text.is_empty() {
            edited.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
        }
        edited.push_str(&fresh_text(id));
    }
    verified(edited, &expected)
}

/// `text` without the entry of `id`.
fn without_entry(text: &str, id: &ProjectId) -> Option<String> {
    let mut expected: Table = toml::from_str(text).ok()?;
    expected.get_mut(SECTION)?.as_table_mut()?.remove(FIELD);
    let line = entry_line(id);
    let edited = text
        .split_inclusive('\n')
        .filter(|candidate| candidate.trim() != line.trim())
        .collect();
    verified(edited, &expected)
}

/// The edited text if it means exactly `expected`, otherwise a serialization.
fn verified(edited: String, expected: &Table) -> Option<String> {
    if toml::from_str::<Table>(&edited).is_ok_and(|table| table == *expected) {
        Some(edited)
    } else {
        toml::to_string(expected).ok()
    }
}

fn is_section_header(line: &str) -> bool {
    line.split('#').next().is_some_and(|code| {
        let compact: String = code.chars().filter(|ch| !ch.is_whitespace()).collect();
        compact == format!("[{SECTION}]")
    })
}

fn read_text(path: &Path) -> ProjectMemoryResult<Option<String>> {
    let file = match open_nofollow(path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(ProjectMemoryError::io(path, error)),
    };
    read_capped(file, MAX_SETTINGS_BYTES)
        .map_err(|error| ProjectMemoryError::io(path, error))?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(Some)
        .ok_or_else(|| ProjectMemoryError::SettingsConflict {
            path: path.to_path_buf(),
        })
}

fn write_text(path: &Path, text: &str) -> ProjectMemoryResult<()> {
    write_atomic(path, text.as_bytes(), AtomicWriteOptions::private())
        .map_err(|error| ProjectMemoryError::io(path, error))
}
