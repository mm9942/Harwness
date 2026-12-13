//! One coordinator-local Persona history for the installed definition.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_with_outcome,
};
use harw_runtime::personal_persona::PersonalPersonaOverrides;
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use crate::personal_uia_provision::open_private;

const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;
const LOCK: &str = ".personal-persona.lock";
const VERSION: u8 = 1;

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) fields: PersonalPersonaOverrides,
}

/// The exact reviewed transition stays with each immutable history entry.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    scope: ContentDigest,
    entries: Vec<Revision>,
}

impl Ledger {
    fn current(&self) -> Snapshot {
        self.entries
            .last()
            .map_or_else(Snapshot::default, |entry| Snapshot {
                revision: self.entries.len() as u64,
                fields: entry.fields.clone(),
            })
    }

    fn fields_at(&self, revision: u64) -> Option<PersonalPersonaOverrides> {
        match revision {
            0 => Some(PersonalPersonaOverrides::default()),
            previous => self
                .entries
                .get(usize::try_from(previous - 1).ok()?)
                .map(|entry| entry.fields.clone()),
        }
    }
}

pub(super) fn current(instance: &File, record: &PersonalUiaRecord) -> Result<Snapshot, HostError> {
    Ok(read(instance, scope(record)?)?.current())
}

pub(super) fn fields_at(
    instance: &File,
    record: &PersonalUiaRecord,
    revision: u64,
) -> Result<PersonalPersonaOverrides, HostError> {
    read(instance, scope(record)?)?
        .fields_at(revision)
        .ok_or(HostError::NotFound)
}

/// Atomically publish the approved revision and its receipt as one journal image.
/// Readers see the previous image or the complete new history after interruption.
pub(super) fn append(
    instance: &File,
    instance_path: &Path,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
    fields: PersonalPersonaOverrides,
    receipt: ContentDigest,
    restored_revision: Option<u64>,
) -> Result<Snapshot, HostError> {
    let lock_path = Path::new(LOCK);
    let lock = open_beneath(
        instance.as_fd(),
        lock_path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock().map_err(|_| conflict())?;
    let reopened = open_private(instance_path)?;
    if lock.metadata()?.nlink() != 1
        || !same_file_at(instance.as_fd(), lock_path, &lock)?
        || (instance.metadata()?.dev(), instance.metadata()?.ino())
            != (reopened.metadata()?.dev(), reopened.metadata()?.ino())
    {
        return Err(HostError::Revoked);
    }
    let scope = scope(record)?;
    let mut ledger = read(instance, scope)?;
    if ledger.current() != *expected || (restored_revision.is_none() && fields == expected.fields) {
        return Err(conflict());
    }
    if let Some(source) = restored_revision {
        if source >= expected.revision || ledger.fields_at(source).as_ref() != Some(&fields) {
            return Err(conflict());
        }
    }
    ledger.entries.push(Revision {
        fields,
        receipt,
        restored_revision,
    });
    let bytes = serde_json::to_vec(&ledger).map_err(|_| unavailable())?;
    if bytes.len() > MAX_HISTORY_BYTES {
        return Err(HostError::Storage(
            "Die Personal-UIA-Persona-Historie ist voll.".into(),
        ));
    }
    match write_atomic_at_with_outcome(
        instance.as_fd(),
        OsStr::new(&slot(scope)),
        &bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(ledger.current()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
            "Schreibstatus der Persona-Revision unklar. Lies die aktuelle Revision erneut.".into(),
        )),
    }
}

fn scope(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.persona-history/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
        &record.definition,
    ))
    .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes))
}

fn slot(scope: ContentDigest) -> String {
    format!("persona-{scope}.json")
}

fn read(instance: &File, scope: ContentDigest) -> Result<Ledger, HostError> {
    let name = slot(scope);
    let file = match open_beneath(instance.as_fd(), Path::new(&name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Ledger {
                version: VERSION,
                scope,
                entries: Vec::new(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 || file.metadata()?.len() > MAX_HISTORY_BYTES as u64 {
        return Err(unavailable());
    }
    let mut bytes = Vec::new();
    file.take((MAX_HISTORY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_HISTORY_BYTES {
        return Err(unavailable());
    }
    let ledger: Ledger = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
    if ledger.version != VERSION || ledger.scope != scope {
        return Err(unavailable());
    }
    Ok(ledger)
}

fn conflict() -> HostError {
    HostError::Busy("Die Personal-UIA-Persona-Revision hat sich geändert.".into())
}

fn unavailable() -> HostError {
    HostError::Storage("Die Personal-UIA-Persona-Historie ist nicht verfügbar.".into())
}

#[cfg(test)]
mod tests;
