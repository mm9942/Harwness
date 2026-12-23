//! Owner-wide list of assignment files, used only to find them. Coverage is
//! always read from the assignment itself. A missing entry can hide an
//! assignment, it can never grant one.

use std::fs::File;

use harw_protocol::uia::{ASSISTANT_DEFENSE_ASSIGNMENTS, AssistantScope};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    Assignment, HostError, Principal, Result, State, digest, files, now, read, slot_name, storage,
};

const LIMIT: usize = 64;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    version: u8,
    slots: Vec<ContentDigest>,
}

fn name(scope: &AssistantScope) -> Result<String> {
    let id = digest(&("harw.dod.roster.v1", scope))?;
    Ok(format!("dod-roster-{id}.json"))
}

fn load(directory: &File, name: &str) -> Result<Roster> {
    let Some(roster) = files::load::<Roster>(directory, name)? else {
        return Ok(Roster {
            version: 1,
            slots: Vec::new(),
        });
    };
    if roster.version != 1
        || roster.slots.len() > LIMIT
        || roster
            .slots
            .iter()
            .enumerate()
            .any(|(index, slot)| roster.slots[..index].contains(slot))
    {
        return Err(storage());
    }
    Ok(roster)
}

/// Every listed file with an assignment, including expired ones.
pub(in crate::personal_uia_defense) fn states(
    directory: &File,
    scope: &AssistantScope,
) -> Result<Vec<(String, State)>> {
    let mut found = Vec::new();
    for slot in load(directory, &name(scope)?)?.slots {
        let name = slot_name(slot);
        let state = read(directory, &name)?;
        let Some(assignment) = &state.assignment else {
            continue;
        };
        if assignment.principal.assistant.key.scope != *scope {
            return Err(storage());
        }
        found.push((name, state));
    }
    Ok(found)
}

/// Serializes new assignments of one owner until the new file is written.
pub(super) struct Claim<'a> {
    directory: &'a File,
    name: String,
    _lock: File,
}

impl<'a> Claim<'a> {
    pub fn hold(directory: &'a File, scope: &AssistantScope) -> Result<Self> {
        let name = name(scope)?;
        let lock = files::exclusive(directory, &name)?;
        Ok(Self {
            directory,
            name,
            _lock: lock,
        })
    }

    pub fn add(&self, id: ContentDigest) -> Result<()> {
        let mut roster = load(self.directory, &self.name)?;
        if roster.slots.contains(&id) {
            return Ok(());
        }
        let at = now();
        let mut kept = Vec::new();
        for slot in roster.slots {
            if let Some(assignment) = read(self.directory, &slot_name(slot))?.assignment {
                kept.push((slot, assignment.live(at)));
            }
        }
        if kept.len() >= LIMIT {
            kept.retain(|(_, live)| *live);
        }
        if kept.len() >= LIMIT {
            return Err(HostError::Busy(
                "Zu viele aktive DoD-Zuweisungen dieses Owners.".into(),
            ));
        }
        roster.slots = kept.into_iter().map(|(slot, _)| slot).collect();
        roster.slots.push(id);
        files::save(self.directory, &self.name, &roster)
    }
}

/// The live assignment in another file which shares a rule with `next`.
/// Different sources do not make a shared rule acceptable.
pub(super) fn conflict(
    directory: &File,
    next: &Assignment,
    own: &str,
    at: i64,
) -> Result<Option<Principal>> {
    let key = &next.principal.assistant.key;
    let covered = next.covered();
    // Finds assignments from before the roster by their exact rule.
    for rule in &covered {
        let name = Principal::slot_for(&key.scope, rule)?;
        if name == own {
            continue;
        }
        if let Some(other) = read(directory, &name)?.assignment
            && other.live(at)
        {
            return Ok(Some(other.principal));
        }
    }
    let mut siblings = 0;
    for (name, state) in states(directory, &key.scope)? {
        let Some(other) = state
            .assignment
            .filter(|other| name != own && other.live(at))
        else {
            continue;
        };
        if other.covered().iter().any(|rule| covered.contains(rule)) {
            return Ok(Some(other.principal));
        }
        siblings += usize::from(other.principal.assistant.key == *key);
    }
    if siblings >= ASSISTANT_DEFENSE_ASSIGNMENTS {
        return Err(HostError::Busy(
            "Diese Assistenz hat bereits die Höchstzahl aktiver DoD-Zuweisungen.".into(),
        ));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::super::{covering, fixture};
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn overlapping_rules_name_the_other_live_assistant() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let at = now();
        let first = fixture::principal("assistant-a", "egress-flow")?;
        let second = fixture::principal("assistant-b", "listener-new")?;
        let terms = || fixture::terms(&["egress-flow"], &["egress"]);

        // An empty slot of a rule which a wide assignment already covers.
        let end = at + 600;
        fixture::put(&directory, &first, Some(terms()?), end)?;
        assert!(fixture::put(&directory, &second, None, end).is_err());
        let scope = &first.assistant.key.scope;
        let (name, state) = covering(&directory, scope, "listener-new", at)?.ok_or("covered")?;
        assert_eq!(name, first.slot()?);
        assert!(state.current(&first).is_ok());
        assert!(covering(&directory, scope, "exec", at)?.is_none());

        // The other direction finds a single rule and names its assistant.
        let other = tempfile::tempdir()?;
        let other = File::open(other.path())?;
        fixture::put(&other, &second, None, end)?;
        let (locked, next) = fixture::prepare(&other, &first, Some(terms()?), end)?;
        let found = locked.conflict(&next)?.ok_or("conflict")?;
        assert_eq!(found.assistant.key.instance_id.as_str(), "assistant-b");
        assert!(locked.store(&next).is_err());
        // Different sources are still the same finding rule.
        let mut narrowed = terms()?;
        narrowed.scope.sources = vec!["flows".into()];
        let (locked, next) = fixture::prepare(&other, &first, Some(narrowed), end)?;
        assert!(locked.conflict(&next)?.is_some());
        Ok(())
    }

    #[test]
    fn an_expired_assignment_and_an_interrupted_write_do_not_block() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let at = now();
        let first = fixture::principal("assistant-a", "egress-flow")?;
        let second = fixture::principal("assistant-b", "listener-new")?;
        let terms = fixture::terms(&["egress-flow"], &["egress"])?;
        let scope = &first.assistant.key.scope;

        // A crash after the roster and before the assignment.
        Claim::hold(&directory, scope)?.add(first.id()?)?;
        assert!(states(&directory, scope)?.is_empty());
        assert!(covering(&directory, scope, "egress-flow", at)?.is_none());

        fixture::put(&directory, &first, Some(terms.clone()), at - 1)?;
        assert!(covering(&directory, scope, "listener-new", at)?.is_none());
        fixture::put(&directory, &second, None, at + 600)?;
        assert!(covering(&directory, scope, "listener-new", at)?.is_some());
        assert!(fixture::put(&directory, &first, Some(terms), at + 600).is_err());
        Ok(())
    }

    #[test]
    fn an_unreadable_roster_is_an_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let directory = File::open(temp.path())?;
        let scope = fixture::principal("assistant-a", "exec")?.assistant.key.scope;
        files::save(&directory, &name(&scope)?, &"damaged")?;
        assert!(states(&directory, &scope).is_err());
        assert!(covering(&directory, &scope, "exec", now()).is_err());
        Ok(())
    }
}
