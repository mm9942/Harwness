//! Devices that may use one personal Assistant, with their exact rights. An
//! owner device can list them, and one with the management right can end the
//! access of another device. Nothing here gives a right. The only way to
//! approve or add a device is the separate access request of plan 26,
//! `docs/planning/pr180-persistent-uia/26-owner-approvals.md`.
//!
//! A visit runs inside a delivery that holds the device policy, the membership
//! and the grant store shared. Take no exclusive lock on them here and call no
//! registry or grant writer other than `revoke_for_manager`.

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::Path,
    sync::Arc,
    time::Instant,
};

use data_encoding::HEXLOWER;
use harw_fsutil::open_dir_at;
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_protocol::{
    PortError,
    uia::{
        AssistantCapability, AssistantDeviceRight as Right, AssistantDeviceRow as Row,
        AssistantDeviceState as DeviceState, AssistantDevicesAction as Action,
        AssistantDevicesReply as Reply, AssistantDevicesRequest as Request,
        AssistantDevicesResult as Outcome, AssistantInstanceKey, AssistantInstanceRef,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantDevicesProvider, AssistantNotebookWitness, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::PersonalUiaRecord,
    uia_grants::{PersonalUiaGrantState, PersonalUiaGrantStore, UNTIL_REVOKED},
};
use harw_types::{ContentDigest, DeviceId, NodeId, TenantId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::Mount;
use crate::{
    admin::{
        audit,
        membership::{MembershipRow, Registry},
    },
    device_access::permanent_access_current,
    personal_uia_grant::{exact_delegate_capabilities, grant_inventory, require_delegate_owner},
    personal_uia_workbench::setup::{Source, identity},
};

/// Longest life of an answer. A client reads again afterwards.
const REVIEW_SECS: i64 = 90;
const MAX_REGISTRY_BYTES: usize = 1024 * 1024;
/// Same limit as the protocol. A longer name is left out of the answer.
const MAX_LABEL_BYTES: usize = 256;
/// Bound into every page cursor. Never change it.
const CURSOR: &str = "harw.personal-uia.devices-page/v1";

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut sources = HashMap::new();
    for (instance, directory) in mount.sources() {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: instance.clone(),
            directory,
        };
        if sources.insert(instance, source).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount.host.install_persistent_uia_devices(Arc::new(Fleet {
        sources,
        registry: Arc::clone(mount.membership),
    }))
}

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Fleet {
    sources: HashMap<AssistantInstanceRef, Source>,
    registry: Arc<Registry>,
}

impl AssistantDevicesProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let visit = Visit {
            source: source.clone(),
            registry: Arc::clone(&self.registry),
            record: record.clone(),
            member: admission.member().clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(request, attached)
    }
}

/// One stored grant with the time of its last write.
type Granted = (PersonalUiaGrantState, Option<Timestamp>);

/// A device that may appear in the list, before its binding is checked.
struct Candidate {
    device: DeviceId,
    label: Option<String>,
    grant: Option<Granted>,
}

/// The current binding of a device to the owner of this assistant.
struct Binding {
    member: VerifiedUserMembership,
    /// The grant has no end and is in effect: an owner device, or the stored
    /// permanent approval for exactly this grant and role.
    permanent: bool,
    /// An owner device that may also approve.
    delegate: bool,
    manages: bool,
}

struct Stores {
    directory: File,
    live: PersonalUiaGrantStore,
    /// Reads rows of every binding, also expired and revoked ones.
    list: PersonalUiaGrantStore,
}

struct Visit {
    source: Source,
    registry: Arc<Registry>,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let instance = &self.source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.source.current()?;
        require_delegate_owner(&self.source.remote, &self.member)
    }

    fn stores(&self) -> Result<Stores, HostError> {
        let open = || open_dir_at(self.source.directory.as_fd(), Path::new("grants"));
        let instance = &self.source.instance;
        Ok(Stores {
            directory: open()?,
            live: PersonalUiaGrantStore::from_directory(
                open()?,
                instance.clone(),
                self.registry.clone(),
            )?
            .with_floor(crate::personal_uia_provision::open_private(
                &self
                    .source
                    .remote
                    .join(crate::personal_uia_provision::STORE)
                    .join("catalog"),
            )?)?,
            list: PersonalUiaGrantStore::from_maintenance_directory(
                open()?,
                instance.key.clone(),
                instance.coordinator.node.clone(),
                instance.coordinator.key_fingerprint,
                self.registry.clone(),
            )?
            .with_floor(crate::personal_uia_provision::open_private(
                &self
                    .source
                    .remote
                    .join(crate::personal_uia_provision::STORE)
                    .join("catalog"),
            )?)?,
        })
    }

    fn can_manage(&self, stores: &Stores) -> Result<bool, HostError> {
        stores
            .live
            .manages_devices(&self.member, self.revision, self.expires_at, &self.record)
    }

    fn execute(
        self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let stores = self.stores()?;
        let can_manage = self.can_manage(&stores)?;
        let live = || attached() && self.current().is_ok() && fresh(started, now, until);
        let (result, evidence) = match &request.action {
            Action::Page { after, limit } => {
                let (rows, next) = self.page(
                    &stores,
                    after.as_deref(),
                    usize::from(*limit),
                    can_manage,
                    now,
                )?;
                if !live() {
                    return Err(HostError::Revoked);
                }
                let evidence = Evidence::Page {
                    devices: rows
                        .iter()
                        .map(|row| (row.device.clone(), row.changed_at))
                        .collect(),
                    snapshot: snapshot(&rows)?,
                };
                (Outcome::Page { rows, next }, evidence)
            }
            Action::Revoke { device, expected } => {
                let outcome = self.revoke(&stores, device, *expected, can_manage, &live);
                self.audit(&outcome);
                let outcome = outcome?;
                let evidence = match &outcome {
                    Outcome::Revoked { device, revision } => Evidence::Tombstone {
                        device: device.clone(),
                        revision: *revision,
                    },
                    _ => Evidence::Unchanged,
                };
                (outcome, evidence)
            }
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            checked_at: now,
            expires_at: until,
            can_manage,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        let witness = Witness {
            visit: self,
            can_manage,
            evidence,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    /// An error leaves the outcome unknown. It is never repeated here and
    /// never reported as a conflict.
    fn revoke(
        &self,
        stores: &Stores,
        device: &DeviceId,
        expected: NonZeroU64,
        can_manage: bool,
        live: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        if !can_manage || device == &self.member.device {
            return Ok(Outcome::Protected);
        }
        if !live() {
            return Err(HostError::Revoked);
        }
        let revoked = stores.live.revoke_for_manager(
            &self.member,
            self.revision,
            self.expires_at,
            &self.record,
            device,
            expected,
        )?;
        Ok(
            revoked.map_or(Outcome::Conflict, |revision| Outcome::Revoked {
                device: device.clone(),
                revision,
            }),
        )
    }

    /// One entry for each attempt, without a device, user or instance.
    fn audit(&self, outcome: &Result<Outcome, HostError>) {
        let (outcome, revision) = match outcome {
            Ok(Outcome::Revoked { revision, .. }) => ("revoked", Some(revision.get())),
            Ok(Outcome::Conflict) => ("conflict", None),
            Ok(Outcome::Protected) => ("protected", None),
            Ok(Outcome::Page { .. }) | Err(_) => ("failed", None),
        };
        audit::record(
            &self.source.home,
            "assistant_device_revoke",
            "remote",
            json!({"outcome": outcome, "revision": revision}),
        );
    }

    /// Unrevoked devices of this tenant. One unreadable line refuses all.
    fn enrolled(&self) -> Result<Vec<DeviceRecord>, HostError> {
        let scan = DeviceRegistry::new(&self.source.remote)
            .scan_bounded(MAX_REGISTRY_BYTES)
            .map_err(|_| HostError::Revoked)?;
        if !scan.rejected.is_empty() {
            return Err(HostError::Revoked);
        }
        let tenant = &self.source.instance.key.scope.tenant;
        Ok(scan
            .records
            .into_iter()
            .filter(|row| !row.revoked && &row.tenant == tenant)
            .collect())
    }

    fn page(
        &self,
        stores: &Stores,
        after: Option<&str>,
        limit: usize,
        can_manage: bool,
        now: Timestamp,
    ) -> Result<(Vec<Row>, Option<String>), HostError> {
        let mut candidates = BTreeMap::new();
        for row in self.enrolled()? {
            candidates.insert(
                row.device.as_str().to_owned(),
                Candidate {
                    device: row.device,
                    label: label(&row.label),
                    grant: None,
                },
            );
        }
        for (device, state, changed_at) in grant_inventory(&stores.directory, &stores.list)? {
            candidates
                .entry(device.as_str().to_owned())
                .or_insert_with(|| Candidate {
                    device,
                    label: None,
                    grant: None,
                })
                .grant = Some((state, changed_at));
        }
        paged(
            &self.source.instance.key,
            candidates.into_values(),
            after,
            limit,
            |candidate| self.row(stores, candidate, can_manage, now),
        )
    }

    /// `None` for an enrolled device that has no grant and does not belong to
    /// the owner of this assistant.
    fn row(
        &self,
        stores: &Stores,
        candidate: &Candidate,
        can_manage: bool,
        now: Timestamp,
    ) -> Result<Option<Row>, HostError> {
        let binding = self.binding(stores, candidate)?;
        if binding.is_none() && candidate.grant.is_none() {
            return Ok(None);
        }
        project(
            candidate,
            binding.as_ref(),
            &self.member.device,
            can_manage,
            now,
        )
        .map(Some)
    }

    fn binding(
        &self,
        stores: &Stores,
        candidate: &Candidate,
    ) -> Result<Option<Binding>, HostError> {
        let scope = &self.source.instance.key.scope;
        let Ok(view) = self.registry.setup_view(&candidate.device) else {
            return Ok(None);
        };
        let MembershipRow::Active { user, issued } = view.row else {
            return Ok(None);
        };
        if user != scope.user_id || view.tenant != scope.tenant.as_str() {
            return Ok(None);
        }
        let member = VerifiedUserMembership {
            user_id: user,
            tenant: TenantId::try_from_str(view.tenant).map_err(|_| HostError::Revoked)?,
            device: candidate.device.clone(),
            node: NodeId::try_from_str(view.node).map_err(|_| HostError::Revoked)?,
            key_fingerprint: HEXLOWER
                .decode(view.fingerprint.as_bytes())
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or(HostError::Revoked)?,
            issued_revision: issued,
        };
        let grant = candidate
            .grant
            .as_ref()
            .map(|(state, _)| state)
            .filter(|state| !state.revoked && names(state, &member));
        let holds = |right| grant.is_some_and(|state| state.capabilities.contains(&right));
        let delegate = [
            AssistantCapability::DelegateTasks,
            AssistantCapability::Configure,
            AssistantCapability::ManageLifecycle,
            AssistantCapability::CancelTasks,
            AssistantCapability::SteerTasks,
        ]
        .into_iter()
        .any(holds)
            && require_delegate_owner(&self.source.remote, &member).is_ok();
        let manages = match grant {
            Some(state) if holds(AssistantCapability::ManageDevices) => {
                require_delegate_owner(&self.source.remote, &member).is_ok()
                    && stores.live.manages_devices(
                        &member,
                        state.revision,
                        state.expires_at,
                        &self.record,
                    )?
            }
            _ => false,
        };
        let permanent = match grant {
            Some(state) => permanent(
                &self.source.remote,
                &member,
                &self.source.instance.key,
                state,
            )?,
            None => false,
        };
        Ok(Some(Binding {
            member,
            permanent,
            delegate,
            manages,
        }))
    }

    /// Project the shown devices once more without moving any time.
    fn unchanged(
        &self,
        stores: &Stores,
        devices: &[(DeviceId, Option<Timestamp>)],
        can_manage: bool,
        checked: Timestamp,
    ) -> Result<ContentDigest, HostError> {
        let enrolled = self.enrolled()?;
        let mut rows = Vec::with_capacity(devices.len());
        for (device, changed_at) in devices {
            let candidate = Candidate {
                device: device.clone(),
                label: enrolled
                    .iter()
                    .find(|row| &row.device == device)
                    .and_then(|row| label(&row.label)),
                grant: stores
                    .list
                    .administrative_state(device)?
                    .map(|state| (state, *changed_at)),
            };
            rows.push(
                self.row(stores, &candidate, can_manage, checked)?
                    .ok_or(HostError::Revoked)?,
            );
        }
        snapshot(&rows)
    }
}

/// The check that every use of a grant without an end passes. An unreadable
/// approval list is an error, never a rest state.
fn permanent(
    remote: &Path,
    member: &VerifiedUserMembership,
    instance: &AssistantInstanceKey,
    grant: &PersonalUiaGrantState,
) -> Result<bool, HostError> {
    if grant.expires_at != UNTIL_REVOKED {
        return Ok(false);
    }
    match permanent_access_current(remote, member, instance, grant.revision, grant.expires_at) {
        Ok(()) => Ok(true),
        Err(HostError::Revoked) => Ok(false),
        Err(error) => Err(error),
    }
}

fn names(grant: &PersonalUiaGrantState, member: &VerifiedUserMembership) -> bool {
    grant.node == member.node
        && grant.key_fingerprint == member.key_fingerprint
        && grant.membership_revision == member.issued_revision
}

fn standing(
    grant: Option<&PersonalUiaGrantState>,
    binding: Option<&Binding>,
    now: Timestamp,
) -> DeviceState {
    let Some(grant) = grant else {
        return DeviceState::Missing;
    };
    if grant.revoked {
        return DeviceState::Revoked;
    }
    let Some(binding) = binding.filter(|binding| names(grant, &binding.member)) else {
        return DeviceState::Stale;
    };
    if grant.expires_at <= now {
        DeviceState::Expired
    } else if grant.expires_at == UNTIL_REVOKED && !binding.permanent {
        DeviceState::Dormant
    } else {
        DeviceState::Active
    }
}

/// Only what the device can use now. The stored grant may name more.
fn rights(grant: &PersonalUiaGrantState, binding: &Binding) -> Vec<Right> {
    let holds = |right| grant.capabilities.contains(&right);
    [
        (Right::Discover, holds(AssistantCapability::Discover)),
        (
            Right::ReadConversation,
            holds(AssistantCapability::ReadConversation),
        ),
        (Right::SendMessage, holds(AssistantCapability::SendMessage)),
        (
            Right::Configure,
            binding.delegate && holds(AssistantCapability::Configure),
        ),
        (
            Right::ObserveActivity,
            holds(AssistantCapability::ObserveActivity),
        ),
        (
            Right::DelegateTasks,
            binding.delegate && exact_delegate_capabilities(&grant.capabilities),
        ),
        (
            Right::ReadPersonaRevision,
            holds(AssistantCapability::ReadPersonaRevision),
        ),
        (
            Right::ManageLifecycle,
            binding.delegate && holds(AssistantCapability::ManageLifecycle),
        ),
        (
            Right::CancelTasks,
            binding.delegate && holds(AssistantCapability::CancelTasks),
        ),
        (
            Right::SteerTasks,
            binding.delegate && holds(AssistantCapability::SteerTasks),
        ),
        (Right::ManageDevices, binding.manages),
    ]
    .into_iter()
    .filter_map(|(right, usable)| usable.then_some(right))
    .collect()
}

fn project(
    candidate: &Candidate,
    binding: Option<&Binding>,
    asking: &DeviceId,
    can_manage: bool,
    now: Timestamp,
) -> Result<Row, HostError> {
    let (grant, changed_at) = match &candidate.grant {
        Some((state, changed_at)) => (Some(state), *changed_at),
        None => (None, None),
    };
    let mut state = standing(grant, binding, now);
    let rights = match (state, grant, binding) {
        (DeviceState::Active, Some(grant), Some(binding)) => rights(grant, binding),
        _ => Vec::new(),
    };
    if state == DeviceState::Active && rights.is_empty() {
        if grant.is_none_or(|grant| grant.expires_at != UNTIL_REVOKED) {
            return Err(HostError::Revoked);
        }
        state = DeviceState::Dormant;
    }
    // Without a current binding only the grant itself names a node and key.
    let (node, key) = match (binding, grant) {
        (Some(binding), _) => (&binding.member.node, &binding.member.key_fingerprint),
        (None, Some(grant)) => (&grant.node, &grant.key_fingerprint),
        (None, None) => return Err(HostError::Revoked),
    };
    let current = &candidate.device == asking;
    Ok(Row {
        device: candidate.device.clone(),
        node: node.clone(),
        // The name of a device that now belongs to someone else stays private.
        label: binding.and_then(|_| candidate.label.clone()),
        fingerprint: HEXLOWER.encode(&key[..8]),
        state,
        rights,
        grant_revision: grant.map(|grant| grant.revision),
        expires_at: grant
            .map(|grant| grant.expires_at)
            .filter(|time| *time != UNTIL_REVOKED),
        changed_at: changed_at.filter(|time| *time <= now),
        current,
        can_revoke: can_manage
            && !current
            && matches!(state, DeviceState::Active | DeviceState::Dormant),
    })
}

fn label(text: &str) -> Option<String> {
    let valid = !text.is_empty()
        && text.trim() == text
        && text.len() <= MAX_LABEL_BYTES
        && !text.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        });
    valid.then(|| text.to_owned())
}

fn cursor(key: &AssistantInstanceKey, device: &DeviceId) -> Result<String, HostError> {
    let bytes = serde_json::to_vec(&(CURSOR, key, device)).map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&bytes).to_string())
}

/// Candidates arrive sorted by device. A cursor that no longer names a row is
/// refused, so a client starts again instead of missing a device.
fn paged(
    key: &AssistantInstanceKey,
    candidates: impl IntoIterator<Item = Candidate>,
    after: Option<&str>,
    limit: usize,
    mut row: impl FnMut(&Candidate) -> Result<Option<Row>, HostError>,
) -> Result<(Vec<Row>, Option<String>), HostError> {
    let mut candidates = candidates.into_iter();
    if let Some(after) = after {
        let last = candidates
            .by_ref()
            .find(|candidate| cursor(key, &candidate.device).is_ok_and(|value| value == after))
            .ok_or(HostError::Revoked)?;
        if row(&last)?.is_none() {
            return Err(HostError::Revoked);
        }
    }
    let mut rows: Vec<Row> = Vec::with_capacity(limit);
    for candidate in candidates {
        let Some(next) = row(&candidate)? else {
            continue;
        };
        if rows.len() == limit {
            let last = rows.last().ok_or(HostError::Revoked)?;
            let next = cursor(key, &last.device)?;
            return Ok((rows, Some(next)));
        }
        rows.push(next);
    }
    Ok((rows, None))
}

fn snapshot(rows: &[Row]) -> Result<ContentDigest, HostError> {
    let bytes = serde_json::to_vec(rows).map_err(|_| HostError::Revoked)?;
    Ok(ContentDigest::of(&bytes))
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

enum Evidence {
    Page {
        devices: Vec<(DeviceId, Option<Timestamp>)>,
        snapshot: ContentDigest,
    },
    Tombstone {
        device: DeviceId,
        revision: NonZeroU64,
    },
    Unchanged,
}

struct Witness {
    visit: Visit,
    can_manage: bool,
    evidence: Evidence,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl Witness {
    fn holds(&self) -> Result<bool, HostError> {
        let visit = &self.visit;
        visit.current()?;
        let stores = visit.stores()?;
        let evidence = match &self.evidence {
            Evidence::Page { devices, snapshot } => {
                visit.can_manage(&stores)? == self.can_manage
                    && visit.unchanged(&stores, devices, self.can_manage, self.checked)?
                        == *snapshot
            }
            Evidence::Tombstone { device, revision } => stores
                .list
                .administrative_state(device)?
                .is_some_and(|state| state.revoked && state.revision == *revision),
            Evidence::Unchanged => true,
        };
        Ok(evidence && fresh(self.started, self.checked, self.until))
    }
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard keeps the device policy, membership and
        // grant store shared through the transmission.
        if !self.holds().map_err(|_| PortError::Revoked)? {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{AssistantInstanceId, AssistantScope};
    use harw_types::PermissionTier;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const CHAT: [AssistantCapability; 3] = [
        AssistantCapability::Discover,
        AssistantCapability::ReadConversation,
        AssistantCapability::SendMessage,
    ];

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn binding(device: &str) -> TestResult<Binding> {
        Ok(Binding {
            member: VerifiedUserMembership {
                user_id: "owner".into(),
                tenant: TenantId::try_from_str("tenant")?,
                device: DeviceId::try_from_str(device)?,
                node: NodeId::try_from_str("current-node")?,
                key_fingerprint: [0xab; 32],
                issued_revision: 3,
            },
            permanent: true,
            delegate: true,
            manages: false,
        })
    }

    fn grant(capabilities: &[AssistantCapability]) -> TestResult<PersonalUiaGrantState> {
        Ok(PersonalUiaGrantState {
            node: NodeId::try_from_str("current-node")?,
            key_fingerprint: [0xab; 32],
            membership_revision: 3,
            revision: NonZeroU64::new(7).ok_or("revision")?,
            expires_at: UNTIL_REVOKED,
            capabilities: capabilities.to_vec(),
            revoked: false,
        })
    }

    fn candidate(device: &str, state: Option<PersonalUiaGrantState>) -> TestResult<Candidate> {
        Ok(Candidate {
            device: DeviceId::try_from_str(device)?,
            label: Some("Tablet".into()),
            grant: match state {
                Some(state) => Some((state, Some(at(50)?))),
                None => None,
            },
        })
    }

    fn show(
        state: Option<PersonalUiaGrantState>,
        binding: Option<&Binding>,
        asking: &str,
        can_manage: bool,
    ) -> TestResult<Row> {
        Ok(project(
            &candidate("tablet", state)?,
            binding,
            &DeviceId::try_from_str(asking)?,
            can_manage,
            at(100)?,
        )?)
    }

    #[test]
    fn every_state_follows_the_grant_and_the_current_binding() -> TestResult {
        let owner = binding("tablet")?;
        let mut other = binding("tablet")?;
        other.permanent = false;
        other.delegate = false;

        let missing = show(None, Some(&owner), "phone", true)?;
        assert_eq!(missing.state, DeviceState::Missing);
        assert!(missing.rights.is_empty() && missing.grant_revision.is_none());
        assert!(missing.expires_at.is_none() && missing.changed_at.is_none());
        assert!(!missing.can_revoke);

        let active = show(Some(grant(&CHAT)?), Some(&owner), "phone", true)?;
        assert_eq!(active.state, DeviceState::Active);
        assert_eq!(
            active.rights,
            [Right::Discover, Right::ReadConversation, Right::SendMessage]
        );
        // The marker of a permanent grant never appears as a time.
        assert!(active.expires_at.is_none() && active.can_revoke);
        assert_eq!(active.fingerprint, "ab".repeat(8));
        assert_eq!(active.changed_at, Some(at(50)?));

        let dormant = show(Some(grant(&CHAT)?), Some(&other), "phone", true)?;
        assert_eq!(dormant.state, DeviceState::Dormant);
        assert!(dormant.rights.is_empty() && dormant.can_revoke);

        let mut timed = grant(&CHAT)?;
        timed.expires_at = at(101)?;
        let shown = show(Some(timed.clone()), Some(&other), "phone", true)?;
        assert_eq!(shown.state, DeviceState::Active);
        assert_eq!(shown.expires_at, Some(at(101)?));
        timed.expires_at = at(100)?;
        let expired = show(Some(timed), Some(&other), "phone", true)?;
        assert_eq!(expired.state, DeviceState::Expired);
        assert!(expired.rights.is_empty() && !expired.can_revoke);

        let mut moved = grant(&CHAT)?;
        moved.membership_revision = 2;
        moved.node = NodeId::try_from_str("old-node")?;
        moved.key_fingerprint = [0xcd; 32];
        let stale = show(Some(moved.clone()), Some(&owner), "phone", true)?;
        assert_eq!(stale.state, DeviceState::Stale);
        assert_eq!(stale.node.as_str(), "current-node");
        let gone = show(Some(moved.clone()), None, "phone", true)?;
        assert_eq!(gone.state, DeviceState::Stale);
        assert_eq!(gone.node.as_str(), "old-node");
        assert_eq!(gone.fingerprint, "cd".repeat(8));
        assert!(gone.label.is_none() && !gone.can_revoke);
        moved.revoked = true;
        let revoked = show(Some(moved), None, "phone", true)?;
        assert_eq!(revoked.state, DeviceState::Revoked);
        assert!(show(None, None, "phone", true).is_err());
        Ok(())
    }

    #[test]
    fn a_permanent_approval_keeps_a_device_active_until_its_role_changes() -> TestResult {
        use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

        use crate::device_access::{Permanent, approve_permanent};

        let remote = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let registry = DeviceRegistry::new(remote.path());
        let mut device = binding("tablet")?;
        let member = device.member.clone();
        registry.enroll(&DeviceRecord {
            node_id: member.node.clone(),
            device: member.device.clone(),
            tenant: member.tenant.clone(),
            tier: PermissionTier::Operator,
            revoked: false,
            label: "Tablet".into(),
            approve_optin: false,
        })?;
        let instance = AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("issuer")?,
                issuer_key_fingerprint: [1; 32],
                tenant: member.tenant.clone(),
                user_id: "u_10000000000000000000000000000000".into(),
            },
            instance_id: AssistantInstanceId::parse("uia-example")?,
        };
        let state = grant(&CHAT)?;
        device.delegate = false;
        let mut seen = || -> TestResult<DeviceState> {
            device.permanent = permanent(remote.path(), &member, &instance, &state)?;
            Ok(show(Some(state.clone()), Some(&device), "phone", true)?.state)
        };
        assert_eq!(seen()?, DeviceState::Dormant);

        approve_permanent(
            remote.path(),
            Permanent {
                device: member.device.clone(),
                key_fingerprint: member.key_fingerprint,
                instance: instance.clone(),
                role: PermissionTier::Operator,
                grant_revision: state.revision,
            },
        )?;
        assert_eq!(seen()?, DeviceState::Active);
        registry.set_tier(&member.device, PermissionTier::Observer)?;
        assert_eq!(seen()?, DeviceState::Dormant);
        Ok(())
    }

    #[test]
    fn only_a_manager_can_revoke_and_never_itself() -> TestResult {
        let owner = binding("tablet")?;
        let own = show(Some(grant(&CHAT)?), Some(&owner), "tablet", true)?;
        assert!(own.current && !own.can_revoke);
        let seen = show(Some(grant(&CHAT)?), Some(&owner), "phone", false)?;
        assert!(!seen.current && !seen.can_revoke);
        Ok(())
    }

    #[test]
    fn rights_show_only_what_the_device_can_use_now() -> TestResult {
        let mut all = CHAT.to_vec();
        all.extend([
            AssistantCapability::ObserveActivity,
            AssistantCapability::DelegateTasks,
            AssistantCapability::ReadPersonaRevision,
            AssistantCapability::Configure,
            AssistantCapability::ManageLifecycle,
            AssistantCapability::ManageDevices,
        ]);
        let mut device = binding("tablet")?;
        device.manages = true;
        let full = show(Some(grant(&all)?), Some(&device), "phone", true)?;
        assert_eq!(
            full.rights,
            [
                Right::Discover,
                Right::ReadConversation,
                Right::SendMessage,
                Right::Configure,
                Right::ObserveActivity,
                Right::DelegateTasks,
                Right::ReadPersonaRevision,
                Right::ManageLifecycle,
                Right::ManageDevices,
            ]
        );
        device.manages = false;
        device.delegate = false;
        let limited = show(Some(grant(&all)?), Some(&device), "phone", true)?;
        assert_eq!(
            limited.rights,
            [
                Right::Discover,
                Right::ReadConversation,
                Right::SendMessage,
                Right::ObserveActivity,
                Right::ReadPersonaRevision,
            ]
        );
        // Nothing usable is left of a permanent grant, so it is at rest.
        let lifecycle = [AssistantCapability::ManageLifecycle];
        let rest = show(Some(grant(&lifecycle)?), Some(&device), "phone", true)?;
        assert_eq!(rest.state, DeviceState::Dormant);
        let mut timed = grant(&lifecycle)?;
        timed.expires_at = at(200)?;
        assert!(show(Some(timed), Some(&device), "phone", true).is_err());
        Ok(())
    }

    #[test]
    fn unusable_labels_and_future_times_are_left_out() -> TestResult {
        assert_eq!(label("Mein Tablet").as_deref(), Some("Mein Tablet"));
        assert_eq!(label(&"x".repeat(256)).map(|text| text.len()), Some(256));
        for text in ["", " Tablet", "a\nb", "a\u{202e}b", &"x".repeat(257)[..]] {
            assert!(label(text).is_none());
        }
        let mut late = candidate("tablet", Some(grant(&CHAT)?))?;
        late.label = None;
        if let Some((_, changed_at)) = &mut late.grant {
            *changed_at = Some(at(101)?);
        }
        let owner = binding("tablet")?;
        let row = project(
            &late,
            Some(&owner),
            &DeviceId::try_from_str("phone")?,
            true,
            at(100)?,
        )?;
        assert!(row.label.is_none() && row.changed_at.is_none());
        Ok(())
    }

    #[test]
    fn pages_continue_after_the_last_row_and_refuse_a_vanished_cursor() -> TestResult {
        let key = AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("issuer")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("tenant")?,
                user_id: "owner".into(),
            },
            instance_id: AssistantInstanceId::parse("uia-example")?,
        };
        let devices = |skip: Option<usize>| -> TestResult<Vec<Candidate>> {
            (0..17)
                .filter(|index| Some(*index) != skip)
                .map(|index| candidate(&format!("device-{index:02}"), None))
                .collect()
        };
        let binding = binding("any")?;
        let asking = DeviceId::try_from_str("phone")?;
        let now = at(100)?;
        let row = |candidate: &Candidate| {
            // An enrolled device of someone else is no row.
            if candidate.device.as_str() == "device-03" {
                return Ok(None);
            }
            project(candidate, Some(&binding), &asking, false, now).map(Some)
        };
        let (first, next) = paged(&key, devices(None)?, None, 8, row)?;
        assert_eq!(first.len(), 8);
        assert_eq!(first[7].device.as_str(), "device-08");
        let next = next.ok_or("missing cursor")?;
        let (second, last) = paged(&key, devices(None)?, Some(&next), 16, row)?;
        assert_eq!(second.len(), 8);
        assert_eq!(second[0].device.as_str(), "device-09");
        assert!(last.is_none());
        let (all, last) = paged(&key, devices(None)?, None, 16, row)?;
        assert!(all.len() == 16 && last.is_none());

        assert!(paged(&key, devices(Some(8))?, Some(&next), 8, row).is_err());
        assert!(paged(&key, devices(None)?, Some("other"), 8, row).is_err());
        let hidden = cursor(&key, &DeviceId::try_from_str("device-03")?)?;
        assert!(paged(&key, devices(None)?, Some(&hidden), 8, row).is_err());
        Ok(())
    }
}
