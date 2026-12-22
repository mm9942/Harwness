//! One private file per incident beside the incident store. It belongs to the
//! owner, not to one assistant. Reading creates nothing, and a damaged file is
//! never a missing plan.

use std::{fs::File, os::fd::AsFd as _, path::Path};

use harw_fsutil::{read_dir_names, unlink_at};
use harw_protocol::dod::incident::IncidentRecord;
use harw_session_host::HostError;
use harw_types::ContentDigest;

use super::{Result, assessment, denied, digest, plan::RecoveryPlan};
use crate::personal_uia_defense::state::{Locked, files};

pub(super) const MAX_PLANS: usize = 64;

pub(super) struct Found {
    pub plan: Option<RecoveryPlan>,
    /// Other plans of incidents which were joined into this one.
    pub joined: usize,
}

fn unreadable() -> HostError {
    HostError::Storage("Ungültiger oder nicht sicher lesbarer Wiederherstellungsplan.".into())
}

fn uncertain() -> HostError {
    HostError::Storage(
        "Speicherstatus des Wiederherstellungsplans unklar. Vor weiterer Aktion den Vorfall erneut ansehen."
            .into(),
    )
}

/// The common start of every file name and the lock name of this owner.
fn owner(locked: &Locked<'_>) -> Result<String> {
    let scope = &locked.principal.assistant.key.scope;
    Ok(format!(
        "dod-recovery-{}",
        digest(&("harw.dod.recovery-owner.v1", scope))?
    ))
}

fn file_name(owner: &str, incident: ContentDigest) -> String {
    format!("{owner}-{incident}.json")
}

fn load(directory: &File, owner: &str, incident: ContentDigest) -> Result<Option<RecoveryPlan>> {
    let stored = files::load::<RecoveryPlan>(directory, &file_name(owner, incident));
    let Some(plan) = stored.map_err(|_| unreadable())? else {
        return Ok(None);
    };
    plan.valid(incident)
        .then_some(Some(plan))
        .ok_or_else(unreadable)
}

/// The plan of this incident, else the newest one of an incident which was
/// joined into it. Takes no lock.
pub(super) fn find(locked: &Locked<'_>, record: &IncidentRecord) -> Result<Found> {
    let owner = owner(locked)?;
    let own = load(locked.remote, &owner, record.id)?;
    let mut others = Vec::new();
    for id in &record.absorbed {
        others.extend(load(locked.remote, &owner, *id)?);
    }
    if own.is_some() {
        return Ok(Found {
            plan: own,
            joined: others.len(),
        });
    }
    others.sort_by_key(|plan| (plan.created_at, plan.incident));
    let plan = others.pop();
    Ok(Found {
        plan,
        joined: others.len(),
    })
}

/// Checks the space for one more plan and names the files which have to go for
/// it. Only a verified plan of an incident which no longer exists makes room.
fn settled(locked: &Locked<'_>, owner: &str) -> Result<Vec<String>> {
    let prefix = format!("{owner}-");
    let plans: Vec<ContentDigest> = read_dir_names(locked.remote.as_fd())
        .map_err(|_| unreadable())?
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .filter_map(|name| {
            let id = name.strip_prefix(&prefix)?.strip_suffix(".json")?;
            id.parse().ok()
        })
        .collect();
    if plans.len() < MAX_PLANS {
        return Ok(Vec::new());
    }
    let records = assessment::recorded(locked)?;
    let settled: Vec<String> = plans
        .iter()
        .filter(|id| {
            let known = records
                .iter()
                .any(|record| record.id == **id || record.absorbed.contains(id));
            !known
                && matches!(
                    load(locked.remote, owner, **id),
                    Ok(Some(RecoveryPlan {
                        verification: Some(_),
                        ..
                    }))
                )
        })
        .map(|id| file_name(owner, *id))
        .collect();
    if plans.len() - settled.len() >= MAX_PLANS {
        return Err(denied(
            "Die Höchstzahl der Wiederherstellungspläne ist erreicht. Zuerst offene Pläne abschließen.",
        ));
    }
    Ok(settled)
}

/// The only writer of the plans of one owner, as long as it exists.
pub(super) struct Writer<'a> {
    remote: &'a File,
    incident: ContentDigest,
    name: String,
    /// Files which make room for a new one, removed only with the save.
    settled: Vec<String>,
    _lock: File,
}

impl<'a> Writer<'a> {
    /// Succeeds only if the stored plan is still exactly `held`. Changes no
    /// plan, because the confirmation is checked after this.
    pub fn hold(
        locked: &Locked<'a>,
        record: &IncidentRecord,
        held: Option<&RecoveryPlan>,
    ) -> Result<Self> {
        let owner = owner(locked)?;
        let lock = files::exclusive(locked.remote, &owner)?;
        if find(locked, record)?.plan.as_ref() != held {
            return Err(HostError::Revoked);
        }
        let settled = if load(locked.remote, &owner, record.id)?.is_none() {
            settled(locked, &owner)?
        } else {
            Vec::new()
        };
        Ok(Self {
            remote: locked.remote,
            incident: record.id,
            name: file_name(&owner, record.id),
            settled,
            _lock: lock,
        })
    }

    /// Writes once. After any error only a new look at the incident helps.
    pub fn save(&self, next: &RecoveryPlan) -> Result<()> {
        if !next.valid(self.incident) {
            return Err(uncertain());
        }
        for name in &self.settled {
            unlink_at(self.remote.as_fd(), Path::new(name)).map_err(|_| uncertain())?;
        }
        files::save(self.remote, &self.name, next).map_err(|_| uncertain())
    }
}
