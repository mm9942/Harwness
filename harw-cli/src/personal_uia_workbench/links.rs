//! Follow the links between notes and other workbench entries.
//!
//! Every target is looked up again under the rights of the asking device. A
//! busy, offline or foreign source is only out of sight, so it never
//! withdraws a link. The caller already holds the notebook lock. Nothing here
//! opens another notebook, takes a grant lock or starts a runtime.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    num::NonZeroU64,
    path::Path,
};

use harw_knowledge::workbench::assistant::{
    Note,
    link::{Kind, Link, Standing, Target},
};
use harw_ops::workbench::agenda::{Agenda, Binding, Notification, Observation};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_session_store::{JobStore, SessionStoreError};
use harw_types::{ContentDigest, WorkId};
use serde_json::{Value, json};

use super::{Owner, Session, denied, notebook_scope, planning, store::State};
use crate::personal_uia_grant::Target as Assistant;

/// Revision of a visible target, and for a goal or task the digest of its
/// text. Otherwise why there is none.
type Seen = Result<(u64, Option<ContentDigest>), Standing>;

/// What the asking device may see.
pub(super) struct Sight<'a> {
    pub(super) home: &'a Path,
    pub(super) remote: &'a Path,
    pub(super) directory: &'a File,
    pub(super) profile: &'a str,
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) member: &'a VerifiedUserMembership,
    pub(super) binding: &'a Binding,
    pub(super) epoch: NonZeroU64,
}

impl<'a> Sight<'a> {
    pub(super) fn owner(owner: &Owner<'a>, binding: &'a Binding) -> Self {
        Self {
            home: owner.home,
            remote: owner.target.remote_dir(),
            directory: owner.dir,
            profile: owner.target.profile_name(),
            record: owner.record,
            member: owner.target.member(),
            binding,
            epoch: owner.epoch,
        }
    }

    /// The project released to exactly this device and configuration.
    fn project<'s>(&self, state: &'s State) -> Option<(&'s planning::Selection, ContentDigest)> {
        let grant = state.planning.iter().find(|grant| {
            &grant.binding == self.binding
                && grant.config_revision == self.record.config_revision
                && grant.epoch == self.epoch
        })?;
        let scope = notebook_scope(self.record).ok()?;
        let project = grant.selection.project(scope).ok()?;
        Some((&grant.selection, project))
    }

    fn job(&self, id: &WorkId) -> Seen {
        let unknown = Err(Standing::Unknown);
        let Ok(profile) = harw_home::profile_dir(self.home, self.profile) else {
            return unknown;
        };
        let jobs = JobStore::new(&profile);
        let row = match jobs.get(id) {
            Ok(row) => row,
            // Without the store itself nothing proves that the job was removed.
            Err(SessionStoreError::JobNotFound { .. }) if jobs.root().is_dir() => {
                return Err(Standing::Gone);
            }
            Err(_) => return unknown,
        };
        if row.scope.tenant() != &self.member.tenant
            || !jobs.is_ordinary_profile_job(&row).unwrap_or(false)
        {
            return unknown;
        }
        Ok((row.revision, None))
    }

    /// Look up all targets, in the given order. Facts and project entries are
    /// read once together.
    fn find(&self, state: &State, targets: &[Target]) -> Vec<Seen> {
        let mut found: Vec<Seen> = vec![Err(Standing::Unknown); targets.len()];
        let mut facts = (Vec::new(), Vec::new());
        let mut entries = (Vec::new(), Vec::new());
        let project = targets
            .iter()
            .any(|target| matches!(target, Target::Goal { .. } | Target::Task { .. }))
            .then(|| self.project(state))
            .flatten();
        for (index, target) in targets.iter().enumerate() {
            found[index] = match target {
                Target::Note { id } => state
                    .notes
                    .get(id)
                    .and_then(Note::content_revision)
                    .map(|revision| (revision, None))
                    .ok_or(Standing::Gone),
                Target::Job { id } => self.job(id),
                Target::Evidence { schedule, run } => evidence(&state.agenda, schedule, run),
                Target::Memory { space, fact } => {
                    facts.0.push(index);
                    facts.1.push((space.as_str(), fact.as_str()));
                    continue;
                }
                Target::Goal { project: named, .. } | Target::Task { project: named, .. } => {
                    if project.is_some_and(|(_, project)| project == *named) {
                        entries.0.push(index);
                        entries.1.push(target);
                    }
                    continue;
                }
            };
        }
        if !facts.0.is_empty()
            && let Ok(rows) = Assistant::linked_facts(
                self.home,
                self.remote,
                self.directory,
                self.record,
                self.member,
                &facts.1,
            )
        {
            for (index, standing) in facts.0.into_iter().zip(rows) {
                found[index] = match standing {
                    Standing::Live(revision) => Ok((revision, None)),
                    other => Err(other),
                };
            }
        }
        if let Some((selection, _)) = project.filter(|_| !entries.0.is_empty())
            && let Ok(rows) = selection.look(
                self.home,
                self.profile,
                &self.record.instance.scope.tenant,
                &entries.1,
            )
        {
            for (index, row) in entries.0.into_iter().zip(rows) {
                found[index] = row.map(|(revision, pin)| (revision, Some(pin)));
            }
        }
        found
    }
}

/// A run cannot change, so its revision is always one. A run that is no longer
/// kept was not forgotten by the owner.
fn evidence(agenda: &Agenda, schedule: &WorkId, run: &WorkId) -> Seen {
    let run = agenda
        .find(schedule)
        .and_then(|row| row.runs.iter().find(|row| &row.work_id == run))
        .ok_or(Standing::Unknown)?;
    if run.inbox == Notification::Withdrawn {
        return Err(Standing::Gone);
    }
    match run.observation {
        Observation::Measured(_) => Ok((1, None)),
        _ => Err(Standing::Unknown),
    }
}

fn standing(link: &Link, seen: Option<&Seen>) -> Standing {
    match seen {
        None => Standing::Unknown,
        Some(Err(standing)) => *standing,
        // The state of a job always changes. Only its removal matters.
        Some(Ok(_)) if link.kind == Kind::Job => Standing::Live(link.revision),
        Some(Ok((_, pin))) if pin.is_some() && *pin == link.pin => Standing::Live(link.revision),
        Some(Ok((revision, _))) => Standing::Live(*revision),
    }
}

/// Settle every link in memory. True if a state changed. The remote reader
/// uses this for its answer only and never saves.
pub(super) fn look(sight: &Sight<'_>, state: &mut State) -> bool {
    let targets: Vec<Target> = state
        .notes
        .links()
        .filter_map(|link| link.target.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if targets.is_empty() {
        return false;
    }
    let found = sight.find(state, &targets);
    let found: HashMap<Target, Seen> = targets.into_iter().zip(found).collect();
    state.notes.settle_links(|link| {
        let seen = link.target.as_ref().and_then(|target| found.get(target));
        standing(link, seen)
    })
}

/// Settle and keep the links on the owner device. A target that only went out
/// of sight is no reason for a commit.
pub(super) fn refresh(owner: &Owner<'_>, session: &mut Session<'_>) -> Result<bool, HostError> {
    let binding = owner.enrollment(session)?;
    let changed = look(&Sight::owner(owner, &binding), &mut session.state);
    if changed {
        session.save(owner.grant.expires_at)?;
    }
    Ok(changed)
}

/// What a new link pins. Only a target that this device sees can be linked.
pub(super) fn current(
    sight: &Sight<'_>,
    state: &State,
    target: &Target,
) -> Result<(u64, Option<ContentDigest>), HostError> {
    let own = match target {
        Target::Evidence { schedule, .. } => state
            .agenda
            .find(schedule)
            .is_some_and(|row| &row.binding == sight.binding),
        _ => true,
    };
    sight
        .find(state, std::slice::from_ref(target))
        .pop()
        .filter(|_| own)
        .and_then(Result::ok)
        .ok_or_else(|| {
            denied("Das Ziel der Verknüpfung gibt es nicht oder es ist hier nicht sichtbar.")
        })
}

/// Whether the target was removed for good, so that a reader sees the link
/// without it. A target that is only out of sight is not gone.
pub(super) fn gone(sight: &Sight<'_>, state: &State, target: &Target) -> bool {
    matches!(
        sight.find(state, std::slice::from_ref(target)).pop(),
        Some(Err(Standing::Gone))
    )
}

/// The active goal, or the named task of the active plan, in the project
/// released to this device.
pub(super) fn planned(
    sight: &Sight<'_>,
    state: &State,
    task: Option<&str>,
) -> Result<Target, HostError> {
    let (selection, _) = sight.project(state).ok_or_else(|| {
        denied("Ziele und Aufgaben benötigen eine aktuelle Planning-Freigabe dieses Gerätes.")
    })?;
    selection.target(
        sight.home,
        sight.profile,
        &sight.record.instance.scope.tenant,
        notebook_scope(sight.record)?,
        task,
    )
}

/// Links for the owner's own output, numbered like the command expects.
pub(super) fn rows(links: &[Link]) -> Vec<Value> {
    links
        .iter()
        .zip(1_usize..)
        .map(|(link, item)| {
            json!({
                "item": item, "kind": link.kind, "target": link.target,
                "revision": link.revision, "current_revision": link.current,
                "state": link.state(), "visible": link.visible(), "source": link.basis,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(kind: Kind, target: Target, pin: Option<ContentDigest>) -> Link {
        Link {
            kind,
            target: Some(target),
            revision: 3,
            current: Some(3),
            pin,
            basis: false,
        }
    }

    #[test]
    fn only_a_changed_text_or_revision_asks_for_a_review() {
        let id = || WorkId::from_str("one");
        let (old, new) = (ContentDigest::of(b"old"), ContentDigest::of(b"new"));
        let job = link(Kind::Job, Target::Job { id: id() }, None);
        assert_eq!(standing(&job, Some(&Ok((9, None)))), Standing::Live(3));
        let gone = Err(Standing::Gone);
        assert_eq!(standing(&job, Some(&gone)), Standing::Gone);
        let task = Target::Task {
            project: old,
            plan: "plan".into(),
            id: "task".into(),
        };
        let task = link(Kind::Task, task, Some(old));
        // The plan went on, the text of this task did not change.
        assert_eq!(
            standing(&task, Some(&Ok((9, Some(old))))),
            Standing::Live(3)
        );
        assert_eq!(
            standing(&task, Some(&Ok((9, Some(new))))),
            Standing::Live(9)
        );
        assert_eq!(standing(&task, None), Standing::Unknown);
        let fact = Target::Memory {
            space: "home".into(),
            fact: "train".into(),
        };
        let fact = link(Kind::Memory, fact, None);
        assert_eq!(standing(&fact, Some(&Ok((4, None)))), Standing::Live(4));
    }

    #[test]
    fn a_run_that_is_not_kept_any_more_is_not_forgotten() {
        let seen = evidence(
            &Agenda::default(),
            &WorkId::from_str("watch"),
            &WorkId::from_str("work:1"),
        );
        assert_eq!(seen, Err(Standing::Unknown));
    }
}
