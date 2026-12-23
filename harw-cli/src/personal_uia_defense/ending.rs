//! What a retired assistant still holds here and how it ends. Both functions
//! only read or narrow, and only for the exact instance, because all
//! assistants of a profile share this directory. The caller holds membership,
//! epoch and catalog. A file which cannot be read is an error, never empty.

use std::fs::File;

use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::uia_catalog::PersonalUiaRecord;
use jiff::Timestamp;

use super::{
    Result, Target, remote,
    state::{self, Locked, State},
};

/// One assignment or the sharing with one device.
pub(crate) struct Held {
    pub(crate) kind: &'static str,
    pub(crate) id: String,
    pub(crate) revision: u64,
    pub(crate) expires_at: Timestamp,
}

/// Everything `record` still holds, also after its end. `names` are all names
/// in the remote directory of the target.
pub(crate) fn held(
    target: &Target,
    record: &PersonalUiaRecord,
    names: &[String],
) -> Result<Vec<Held>> {
    let directory = remote::opened(target.remote_dir(), target.directory_identity()?)?;
    listed(&directory, &record.instance, names)
}

/// Ends all of it. Repeating this after an interruption is harmless.
pub(crate) fn take_back(
    target: &Target,
    record: &PersonalUiaRecord,
    names: &[String],
) -> Result<()> {
    let directory = remote::opened(target.remote_dir(), target.directory_identity()?)?;
    withdraw(&directory, &record.instance, names)
}

/// Older assignments are missing in the roster, so every file is read.
fn assignments(
    directory: &File,
    key: &AssistantInstanceKey,
    names: &[String],
) -> Result<Vec<(String, State)>> {
    let mut own = Vec::new();
    for name in names {
        if !name.starts_with("dod-assignment-") || name.ends_with(".lock") {
            continue;
        }
        let state = state::read(directory, name)?;
        if state
            .assignment
            .as_ref()
            .is_some_and(|a| a.principal.assistant.key == *key)
        {
            own.push((name.clone(), state));
        }
    }
    Ok(own)
}

fn listed(directory: &File, key: &AssistantInstanceKey, names: &[String]) -> Result<Vec<Held>> {
    let mut rows = Vec::new();
    for (_, state) in assignments(directory, key, names)? {
        if let Some(assignment) = &state.assignment {
            rows.push(Held {
                kind: "defense_assignment",
                id: assignment.principal.id()?.to_string(),
                revision: state.revision,
                expires_at: remote::instant(assignment.expires_unix)?,
            });
        }
    }
    for (device, revision, expires_at) in remote::sharings(directory, key)? {
        rows.push(Held {
            kind: "defense_sharing",
            id: device.as_str().to_owned(),
            revision: revision.get(),
            expires_at,
        });
    }
    Ok(rows)
}

fn withdraw(directory: &File, key: &AssistantInstanceKey, names: &[String]) -> Result<()> {
    for (name, state) in assignments(directory, key, names)? {
        let Some(principal) = state.assignment.as_ref().map(|a| a.principal.clone()) else {
            continue;
        };
        let next = state.unassigned(&principal)?;
        let rule = principal.rule.clone();
        Locked::at(directory, principal, state, name, rule).store(&next)?;
    }
    remote::end_sharing(directory, key)
}

#[cfg(test)]
mod tests {
    use harw_session_host::uia_grants::UNTIL_REVOKED;

    use super::*;
    use crate::personal_uia_defense::state::{files, fixture, now, unlimited};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn names(path: &std::path::Path) -> TestResult<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(path)? {
            names.push(entry?.file_name().into_string().map_err(|_| "name")?);
        }
        Ok(names)
    }

    #[test]
    fn a_retired_assistant_leaves_no_assignment_and_no_sharing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let first = fixture::principal("assistant-a", "exec")?;
        let second = fixture::principal("assistant-b", "egress-flow")?;
        let key = &first.assistant.key;
        fixture::put(&directory, &first, None, unlimited())?;
        fixture::put(&directory, &second, None, unlimited())?;
        // From before the roster, and already past its end.
        let older = fixture::principal("assistant-a", "listener-new")?;
        let state = fixture::assigned(&older, None, now() - 1)?;
        files::save(&directory, &older.slot()?, &state)?;
        // Ended before, its file holds nothing any more.
        let ended = fixture::principal("assistant-a", "baseline-deviation")?;
        let state = fixture::assigned(&ended, None, unlimited())?.unassigned(&ended)?;
        files::save(&directory, &ended.slot()?, &state)?;
        remote::tests::store_sharing(&directory, key)?;

        let rows = listed(&directory, key, &names(temp.path())?)?;
        let count = |kind: &str| rows.iter().filter(|row| row.kind == kind).count();
        assert_eq!((rows.len(), count("defense_sharing")), (3, 1));
        for principal in [&first, &older] {
            let id = principal.id()?.to_string();
            assert!(rows.iter().any(|row| row.id == id && row.revision == 1));
        }
        let lasting = rows.iter().filter(|row| row.expires_at == UNTIL_REVOKED);
        assert_eq!(lasting.count(), 2);

        for _ in 0..2 {
            withdraw(&directory, key, &names(temp.path())?)?;
            assert!(listed(&directory, key, &names(temp.path())?)?.is_empty());
        }
        let other = &second.assistant.key;
        assert_eq!(listed(&directory, other, &names(temp.path())?)?.len(), 1);
        assert!(
            state::read(&directory, &second.slot()?)?
                .current(&second)
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn nothing_held_creates_no_file_and_damage_is_never_empty() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let key = fixture::principal("assistant-a", "exec")?.assistant.key;
        withdraw(&directory, &key, &[])?;
        assert!(names(temp.path())?.is_empty());

        files::save(&directory, "dod-assignment-x.json", &"damaged")?;
        let found = names(temp.path())?;
        assert!(listed(&directory, &key, &found).is_err());
        assert!(withdraw(&directory, &key, &found).is_err());
        Ok(())
    }
}
