//! Policy lives with the verified profile. One primary per owner and rule,
//! independent of instance, prevents two assistants from silently co-owning it.
//! The roster/epoch/catalog lock is held for every read and compare-and-swap.

mod index;

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_private_regular, open_beneath,
    same_file_at, write_atomic_at_with_outcome,
};
use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, DeviceId, HostId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Action, Result, analysis::Execution, assessment::Decision, denied, digest};
use crate::personal_uia_grant::{Target, active_device};
use crate::personal_uia_provision::open_private;

const MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_DECISIONS: usize = 32;
const MAX_TTL: i64 = 24 * 60 * 60;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Principal {
    pub assistant: AssistantInstanceRef,
    pub catalog: ContentDigest,
    pub device: DeviceId,
    pub membership: ContentDigest,
    pub rule: String,
}

impl Principal {
    fn identity(member: &VerifiedUserMembership) -> Result<ContentDigest> {
        digest(&(
            &member.user_id,
            &member.tenant,
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
        ))
    }

    pub(super) fn assigned(directory: &File, member: &VerifiedUserMembership) -> Result<Vec<Self>> {
        index::candidates(directory, member)
    }

    pub(super) fn bind(
        record: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        epoch: NonZeroU64,
        rule: &str,
    ) -> Result<Self> {
        record.require_active()?;
        if member.user_id != record.instance.scope.user_id
            || member.tenant != record.instance.scope.tenant
            || !harw_ops::dod_assignment::valid_rule(rule)
        {
            return Err(HostError::Revoked);
        }
        let principal = Self {
            assistant: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                    epoch,
                },
            },
            catalog: digest(record)?,
            membership: Self::identity(member)?,
            device: member.device.clone(),
            rule: rule.to_owned(),
        };
        principal
            .assistant
            .validate()
            .map_err(|_| HostError::Revoked)?;
        Ok(principal)
    }

    pub(super) fn slot(&self) -> Result<String> {
        Self::slot_for(&self.assistant.key.scope, &self.rule)
    }

    pub(super) fn slot_for(
        scope: &harw_protocol::uia::AssistantScope,
        rule: &str,
    ) -> Result<String> {
        let id = digest(&("harw.dod.primary.v1", scope, rule))?;
        Ok(format!("dod-assignment-{id}.json"))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Installation {
    pub host: HostId,
    pub identity: (u64, u64),
    pub dispatcher: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub revision: NonZeroU64,
    pub expires_unix: i64,
    pub orient: bool,
    pub recommend: bool,
    pub analyze: bool,
    pub recover: bool,
    pub learn: bool,
}

impl Grant {
    fn permits(&self, action: &Action) -> bool {
        match action {
            Action::Observe(_) => true,
            Action::Orient(_) => self.orient,
            Action::Recommend(_) => self.recommend,
            Action::Recover(_) => self.recover,
            Action::Analyze { .. } => self.analyze,
            Action::Learn { .. } | Action::Preferences { .. } => self.learn,
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Assignment {
    pub principal: Principal,
    pub source: Installation,
    pub revision: NonZeroU64,
    pub expires_unix: i64,
    pub grant: Option<Grant>,
    pub decisions: Vec<Decision>,
    pub execution: Option<Execution>,
}

impl Assignment {
    pub fn authorize(&self, principal: &Principal, action: &Action, now: i64) -> Result<&Grant> {
        let grant = self.grant.as_ref().ok_or(HostError::Revoked)?;
        if self.principal != *principal
            || !grant.permits(action)
            || now >= grant.expires_unix
            || grant.expires_unix > self.expires_unix
        {
            return Err(HostError::Revoked);
        }
        Ok(grant)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    pub revision: u64,
    pub assignment: Option<Assignment>,
    #[serde(
        default,
        skip_serializing_if = "super::preferences::Preferences::is_empty"
    )]
    pub preferences: super::preferences::Preferences,
}

impl State {
    pub fn next_revision(&self) -> Result<NonZeroU64> {
        self.revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(HostError::Revoked)
    }

    pub fn current(&self, principal: &Principal) -> Result<&Assignment> {
        self.assignment
            .as_ref()
            .filter(|a| a.principal == *principal)
            .ok_or(HostError::Revoked)
    }

    pub fn edit(&mut self, principal: &Principal) -> Result<&mut Assignment> {
        self.assignment
            .as_mut()
            .filter(|a| a.principal.assistant.key == principal.assistant.key)
            .ok_or(HostError::Revoked)
    }

    fn validate(&self, name: &str) -> Result<()> {
        if self.version != 1 || self.revision == 0 {
            return Err(storage());
        }
        self.preferences.validate(self).map_err(|_| storage())?;
        let Some(a) = &self.assignment else {
            return Ok(());
        };
        if a.principal.slot()? != name
            || a.principal.assistant.validate().is_err()
            || !harw_ops::dod_assignment::valid_rule(&a.principal.rule)
            || !harw_dod_client::is_uuid_v4(&a.source.dispatcher)
            || a.revision.get() > self.revision
            || a.decisions.len() > MAX_DECISIONS
            || a.grant.as_ref().is_some_and(|g| {
                g.revision <= a.revision
                    || g.revision.get() > self.revision
                    || g.expires_unix > a.expires_unix
            })
            || (!a.decisions.is_empty() && !a.grant.as_ref().is_some_and(|grant| grant.learn))
            || a.decisions.iter().any(|d| !d.valid(a))
        {
            return Err(storage());
        }
        Ok(())
    }
}

pub(super) fn expiry(value: &str, now: i64) -> Result<i64> {
    let end = value
        .parse::<jiff::Timestamp>()
        .map_err(|_| denied("Das Ablaufdatum muss ein RFC-3339-Zeitstempel sein."))?
        .as_second();
    if end <= now || end > now.saturating_add(MAX_TTL) {
        return Err(denied(
            "Die Freigabe muss in den nächsten 24 Stunden enden.",
        ));
    }
    Ok(end)
}

pub(super) fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

pub(super) struct Locked<'a> {
    pub principal: Principal,
    pub current: State,
    pub remote: &'a File,
    name: String,
}

impl Locked<'_> {
    pub fn store(&self, next: &State) -> Result<()> {
        // The catalogue holds a shared read guard. Serialize edits to this
        // assignment independently before checking its exact predecessor.
        let lock_name = format!("{}.lock", self.name);
        let lock_path = Path::new(&lock_name);
        let write_lock = open_beneath(
            self.remote.as_fd(),
            lock_path,
            OpenMode {
                create: true,
                ..OpenMode::read_write()
            },
        )?;
        ensure_private_regular(&write_lock)?;
        write_lock
            .try_lock()
            .map_err(|_| HostError::Busy("DoD-Zuweisung ist belegt.".into()))?;
        if write_lock.metadata()?.nlink() != 1
            || !same_file_at(self.remote.as_fd(), lock_path, &write_lock)?
            || next.revision != self.current.next_revision()?.get()
            || read(self.remote, &self.name)? != self.current
        {
            return Err(HostError::Revoked);
        }
        next.validate(&self.name)?;
        let bytes = serde_json::to_vec(next).map_err(|_| storage())?;
        if bytes.len() > MAX_BYTES {
            return Err(storage());
        }
        // Write the lookup hint first. An interrupted write can leave a
        // stale hint, never a grant without a confirmed assignment record.
        if let Some(assignment) = &next.assignment {
            index::register(self.remote, assignment)?;
        }
        match write_atomic_at_with_outcome(
            self.remote.as_fd(),
            OsStr::new(&self.name),
            &bytes,
            AtomicWriteOptions::private(),
        )? {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Speicherstatus der DoD-Zuweisung unklar. Vor weiterer Aktion den Status prüfen."
                    .into(),
            )),
        }
    }
}

pub(super) fn with_locked<T>(
    target: &Target,
    rule: &str,
    operation: impl FnOnce(Locked<'_>) -> Result<T>,
) -> Result<T> {
    target.with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
        let remote = open_private(target.remote_dir())?;
        let meta = remote.metadata()?;
        if (meta.dev(), meta.ino()) != target.directory_identity()? {
            return Err(HostError::Revoked);
        }
        let member = target.member();
        if active_device(target.remote_dir(), member)?.tier != harw_types::PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        let principal = Principal::bind(record, member, epoch, rule)?;
        let name = principal.slot()?;
        let current = read(&remote, &name)?;
        operation(Locked {
            principal,
            current,
            remote: &remote,
            name,
        })
    })
}

fn storage() -> HostError {
    HostError::Storage("Ungültiger oder nicht sicher lesbarer DoD-Zuweisungsspeicher.".into())
}

/// Readers never create a policy or a lock file. A grant was written
/// using the same lock, so its absence on a nonempty slot is a refusal.
pub(super) struct Pinned {
    lock: File,
    name: String,
    pub state: State,
}

impl Pinned {
    pub fn hold(directory: &File, name: String, state: State) -> Result<Self> {
        let lock = open_beneath(
            directory.as_fd(),
            Path::new(&format!("{name}.lock")),
            OpenMode::read_only(),
        )?;
        ensure_private_regular(&lock)?;
        lock.try_lock_shared().map_err(|_| HostError::Revoked)?;
        let pinned = Self { lock, name, state };
        pinned.confirm(directory)?;
        Ok(pinned)
    }

    pub fn confirm(&self, directory: &File) -> Result<()> {
        let path = format!("{}.lock", self.name);
        if self.lock.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), Path::new(&path), &self.lock)?
            || read(directory, &self.name)? != self.state
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(super) fn read(directory: &File, name: &str) -> Result<State> {
    let path = Path::new(name);
    let file = match open_beneath(directory.as_fd(), path, OpenMode::read_only()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(State {
                version: 1,
                revision: 0,
                assignment: None,
                preferences: Default::default(),
            });
        }
        result => result?,
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(storage());
    }
    let mut bytes = Vec::new();
    (&file)
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES || !same_file_at(directory.as_fd(), path, &file)? {
        return Err(storage());
    }
    let state: State = serde_json::from_slice(&bytes).map_err(|_| storage())?;
    state.validate(name)?;
    Ok(state)
}
