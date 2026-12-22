//! Which enrolled devices may read or change the policy. The local owner
//! releases each device on its own. A release until revoked outlives a new
//! start of the host, every other one ends with its device grant.

use std::{fs::File, num::NonZeroU64, path::Path, sync::Arc};

use harw_protocol::uia::{AssistantCapability, AssistantInstanceRef, CoordinatorRef};
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
    uia_grants::UNTIL_REVOKED,
};
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::{Zeroize as _, Zeroizing};

use super::{
    storage::{self, Journal, Writer},
    unavailable,
};
use crate::{
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, active_device, require_delegate_owner},
    personal_uia_provision::INVALID_CONFIRMATION,
    personal_uia_workbench::setup::{Source, identity},
};

const DEVICES: usize = 32;
/// Bound into every stored release. Never change it.
const RELEASE: &str = "harw.personal-uia.assistant-policy.release/v1";

/// Each level includes the ones before it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Access {
    Read,
    /// Also pause and narrow.
    Restrict,
    /// Also relax and resume, each with a step-up.
    Manage,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Share {
    device: DeviceId,
    binding: ContentDigest,
    pub(super) revision: NonZeroU64,
    expires_at: Timestamp,
    pub(super) access: Access,
    /// Keys the reviews and step-ups of this release.
    pub(super) key: [u8; 32],
    /// Start of the host that a release until revoked was given at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch: Option<NonZeroU64>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Shares {
    revision: u64,
    rows: Vec<Share>,
}

impl Journal for Shares {
    const PURPOSE: &'static str = "assistant-policy-access";
    const FILE: &'static str = "assistant-policy-access-v1.sealed";
    const LOCK: &'static str = ".assistant-policy-access.lock";

    fn valid(&self) -> bool {
        self.revision > 0
            && self.rows.len() <= DEVICES
            && self.rows.iter().enumerate().all(|(index, row)| {
                row.revision.get() <= self.revision
                    && row.key != [0; 32]
                    && !self.rows[..index]
                        .iter()
                        .any(|other| other.device == row.device || other.revision == row.revision)
            })
    }
}

/// One device with its exact current grant.
#[derive(Clone, Copy)]
pub(super) struct Visit<'a> {
    pub(super) source: &'a Source,
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) member: &'a VerifiedUserMembership,
    pub(super) revision: NonZeroU64,
    pub(super) expires_at: Timestamp,
}

impl Visit<'_> {
    pub(super) fn current(&self) -> Result<(), HostError> {
        let source = self.source;
        let instance = &source.instance;
        let scope = &self.record.instance.scope;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || scope.user_id != self.member.user_id
            || scope.tenant != self.member.tenant
            || self.member.key_fingerprint == [0; 32]
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, self.member)
    }

    /// `epoch` is the live one, or the earlier one of a release until revoked.
    fn binding_at(&self, epoch: NonZeroU64) -> Result<ContentDigest, HostError> {
        let mut instance = self.source.instance.clone();
        instance.coordinator.epoch = epoch;
        digest(&(
            RELEASE,
            &self.source.profile,
            self.source.identity,
            identity(&self.source.directory)?,
            &instance,
            (
                &self.member.device,
                &self.member.node,
                self.member.key_fingerprint,
                self.member.issued_revision,
            ),
            self.record,
            self.revision,
            self.expires_at,
        ))
    }

    fn lasting_epoch(&self) -> Option<NonZeroU64> {
        (self.expires_at == UNTIL_REVOKED).then_some(self.source.instance.coordinator.epoch)
    }

    /// The release of this device. An epoch before that of the release never
    /// matches.
    pub(super) fn share<'s>(
        &self,
        shares: &'s Shares,
        sharing: Option<NonZeroU64>,
    ) -> Result<&'s Share, HostError> {
        let row = shares
            .rows
            .iter()
            .find(|row| {
                row.device == self.member.device
                    && row.expires_at == self.expires_at
                    && sharing.is_none_or(|revision| row.revision == revision)
            })
            .ok_or(HostError::Revoked)?;
        let live = self.source.instance.coordinator.epoch;
        let epoch = row
            .epoch
            .filter(|own| self.expires_at == UNTIL_REVOKED && *own <= live)
            .unwrap_or(live);
        if row.binding != self.binding_at(epoch)? {
            return Err(HostError::Revoked);
        }
        Ok(row)
    }
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable())
}

fn confirmed(confirm: Option<&str>, expected: ContentDigest) -> Result<bool, HostError> {
    match confirm {
        None => Ok(false),
        Some(value) if value == expected.to_string() => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}

/// Release the policy to the selected device, or withdraw the release.
pub(super) fn share(
    home: &Path,
    target: &Target,
    access: Option<Access>,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    match access {
        None => withdraw(target, confirm),
        Some(access) => release(home, target, access, confirm),
    }
}

/// Possible without any device grant.
fn withdraw(target: &Target, confirm: Option<&str>) -> Result<Value, HostError> {
    target.with_current_work_directory(|dir, record| {
        if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        require_local_writer(target)?;
        let device = &target.member().device;
        let mut value = json!({
            "version": 1,
            "state": "unchanged",
            "access": "off",
            "device": device,
            "instance": record.instance.instance_id,
        });
        let released = |shares: &Shares| shares.rows.iter().any(|row| row.device == *device);
        // Without a release not even a lock file is created.
        if !storage::read::<Shares>(dir, &record.instance)?.is_some_and(|rows| released(&rows)) {
            return Ok(value);
        }
        let writer = Writer::begin::<Shares>(dir, &record.instance)?;
        let mut shares =
            storage::read::<Shares>(dir, &record.instance)?.ok_or_else(unavailable)?;
        let review = digest(&(
            "harw.personal-uia.assistant-policy.revoke/v1",
            target.directory_identity()?,
            identity(dir)?,
            record,
            device,
            shares.revision,
        ))?;
        if !confirmed(confirm, review)? {
            value["state"] = json!("preview");
            value["confirmation"] = json!(review);
            return Ok(value);
        }
        shares.rows.retain(|row| row.device != *device);
        shares.revision = shares.revision.checked_add(1).ok_or_else(unavailable)?;
        writer.save(&shares, || true)?;
        value["state"] = json!("applied");
        Ok(value)
    })
}

fn release(
    home: &Path,
    target: &Target,
    access: Access,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
        require_local_writer(target)?;
        let grant = target.current_send_grant()?;
        if !grant.capabilities.contains(&AssistantCapability::Configure) {
            return Err(HostError::Denied(
                "Dieses Gerät braucht zuerst eine Freigabe für Einstellungen.".into(),
            ));
        }
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            identity: target.directory_identity()?,
            profile: target.profile_name().to_owned(),
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    epoch,
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                },
            },
            directory: Arc::new(dir.try_clone()?),
        };
        let visit = Visit {
            source: &source,
            record,
            member: target.member(),
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.current()?;
            let (applied, revision, review) = enrol(dir, &visit, access, confirm)?;
            let until_revoked = grant.expires_at == UNTIL_REVOKED;
            Ok(json!({
                "version": 1,
                "state": if applied { "applied" } else { "preview" },
                "access": access,
                "device": visit.member.device,
                "instance": record.instance.instance_id,
                "sharing_revision": revision,
                "grant_revision": grant.revision,
                "expires_at": (!until_revoked).then_some(grant.expires_at),
                "until_revoked": until_revoked,
                "may_pause_and_narrow": access >= Access::Restrict,
                "may_relax_with_step_up": access == Access::Manage,
                "confirmation": (!applied).then_some(review),
            }))
        })
    })
}

/// A preview creates no file. Its revision is checked again under the lock.
fn enrol(
    dir: &File,
    visit: &Visit<'_>,
    access: Access,
    confirm: Option<&str>,
) -> Result<(bool, NonZeroU64, ContentDigest), HostError> {
    let key = &visit.record.instance;
    let writer = confirm
        .map(|_| Writer::begin::<Shares>(dir, key))
        .transpose()?;
    let mut shares = storage::read::<Shares>(dir, key)?.unwrap_or_default();
    let revision = shares
        .revision
        .checked_add(1)
        .and_then(NonZeroU64::new)
        .ok_or_else(unavailable)?;
    let binding = visit.binding_at(visit.source.instance.coordinator.epoch)?;
    let review = digest(&(
        "harw.personal-uia.assistant-policy.grant/v1",
        binding,
        revision,
        access,
    ))?;
    let Some(writer) = writer else {
        return Ok((false, revision, review));
    };
    confirmed(confirm, review)?;
    let now = Timestamp::now();
    shares
        .rows
        .retain(|row| row.device != visit.member.device && row.expires_at > now);
    if shares.rows.len() >= DEVICES {
        return Err(HostError::Busy("Zu viele aktive Gerätefreigaben.".into()));
    }
    let mut secret = Zeroizing::new([0; 32]);
    getrandom::fill(&mut secret[..]).map_err(|_| unavailable())?;
    shares.rows.push(Share {
        device: visit.member.device.clone(),
        binding,
        revision,
        expires_at: visit.expires_at,
        access,
        key: *secret,
        epoch: visit.lasting_epoch(),
    });
    shares.revision = revision.get();
    writer.save(&shares, || visit.current().is_ok())?;
    Ok((true, revision, review))
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_types::NodeId;

    use super::*;
    use crate::{
        personal_uia_policy::tests::{TestResult, instance},
        personal_uia_provision::open_private,
    };

    pub(in crate::personal_uia_policy) fn member(
        record: &PersonalUiaRecord,
    ) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: record.instance.scope.user_id.clone(),
            tenant: record.instance.scope.tenant.clone(),
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 1,
        })
    }

    pub(in crate::personal_uia_policy) fn source(
        home: &Path,
        directory: File,
        record: &PersonalUiaRecord,
        epoch: u64,
    ) -> TestResult<Source> {
        Ok(Source {
            home: home.to_owned(),
            remote: home.to_owned(),
            profile: "default".into(),
            identity: identity(&directory)?,
            instance: AssistantInstanceRef {
                key: record.instance.clone(),
                coordinator: CoordinatorRef {
                    epoch: NonZeroU64::new(epoch).ok_or("epoch")?,
                    node: record.coordinator_node.clone(),
                    key_fingerprint: record.coordinator_key,
                },
            },
            directory: Arc::new(directory),
        })
    }

    pub(in crate::personal_uia_policy) fn released(
        visit: &Visit<'_>,
        access: Access,
    ) -> TestResult<Shares> {
        let revision = NonZeroU64::MIN;
        Ok(Shares {
            revision: revision.get(),
            rows: vec![Share {
                device: visit.member.device.clone(),
                binding: visit.binding_at(visit.source.instance.coordinator.epoch)?,
                revision,
                expires_at: visit.expires_at,
                access,
                key: [7; 32],
                epoch: visit.lasting_epoch(),
            }],
        })
    }

    fn private() -> TestResult<(tempfile::TempDir, File)> {
        let folder = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(folder.path())?;
        Ok((folder, directory))
    }

    fn at<'a>(
        source: &'a Source,
        record: &'a PersonalUiaRecord,
        member: &'a VerifiedUserMembership,
        expires_at: Timestamp,
    ) -> Visit<'a> {
        Visit {
            source,
            record,
            member,
            revision: NonZeroU64::MIN,
            expires_at,
        }
    }

    #[test]
    fn only_a_release_until_revoked_survives_a_new_start() -> TestResult {
        let (_root, _, record) = instance()?;
        let (folder, directory) = private()?;
        let member = member(&record)?;
        let confirmed = source(folder.path(), directory, &record, 5)?;
        for (expires_at, lasts) in [
            (UNTIL_REVOKED, true),
            (Timestamp::from_second(4_000_000_000)?, false),
        ] {
            let visit = at(&confirmed, &record, &member, expires_at);
            let shares = released(&visit, Access::Read)?;
            assert!(shares.valid());
            for (epoch, found) in [(4, false), (5, true), (9, lasts)] {
                let mut later = confirmed.clone();
                later.instance.coordinator.epoch = NonZeroU64::new(epoch).ok_or("epoch")?;
                let later = at(&later, &record, &member, expires_at);
                assert_eq!(later.share(&shares, None).is_ok(), found, "{epoch}");
            }
            // Another sharing revision, device or grant never matches.
            let other = NonZeroU64::new(2);
            assert!(visit.share(&shares, other).is_err());
            let mut foreign = member.clone();
            foreign.issued_revision = 2;
            let moved = Visit {
                member: &foreign,
                ..visit
            };
            assert!(moved.share(&shares, None).is_err());
            let regranted = Visit {
                revision: NonZeroU64::new(2).ok_or("revision")?,
                ..visit
            };
            assert!(regranted.share(&shares, None).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_preview_of_a_release_creates_no_file() -> TestResult {
        let (_root, _, record) = instance()?;
        let (folder, directory) = private()?;
        let member = member(&record)?;
        let source = source(folder.path(), directory.try_clone()?, &record, 1)?;
        let visit = Visit {
            source: &source,
            record: &record,
            member: &member,
            revision: NonZeroU64::MIN,
            expires_at: UNTIL_REVOKED,
        };
        let (applied, revision, _) = enrol(&directory, &visit, Access::Manage, None)?;
        assert_eq!((applied, revision.get()), (false, 1));
        assert_eq!(std::fs::read_dir(folder.path())?.count(), 0);
        assert!(enrol(&directory, &visit, Access::Manage, Some("wrong")).is_err());
        assert!(storage::read::<Shares>(&directory, &record.instance)?.is_none());
        Ok(())
    }
}
