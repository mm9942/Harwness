//! Ordered local policy, membership, epoch, catalog, delegation and owner
//! journal fences. Never hold these while dialing or awaiting another node.
use std::{num::NonZeroU64, path::Path};

use harw_plan_bridge::team_contribution::{TeamError, TeamResult};
use harw_session_host::{HostError, SessionHost};
use jiff::Timestamp;

use super::super::{RecordStore, Target, matches_record};
use super::{
    Side,
    grant::Grant,
    journal::{Binding, Entry, Journal},
};
use crate::{personal_uia_cycle::require_local_writer, personal_uia_grant::require_delegate_owner};

pub(super) struct Owner<'a> {
    home: &'a Path,
    target: &'a Target,
    pub binding: Binding,
    pub epoch: NonZeroU64,
    device_grant: Option<(NonZeroU64, Timestamp)>,
}

impl Owner<'_> {
    pub fn live(&self) -> bool {
        harw_home::active_profile_name(self.home) == self.target.profile_name()
            && require_local_writer(self.target).is_ok()
    }

    pub fn permits(&self, grant: &Grant, side: Side, fresh: bool) -> bool {
        let local = grant.party(side);
        let now = Timestamp::now();
        self.live()
            && self.target.record().is_active()
            && matches_record(local, self.target.record())
            && local.instance.coordinator.epoch <= self.epoch
            && (!fresh || local.instance.coordinator.epoch == self.epoch)
            && self.device_grant.is_some_and(|(revision, expiry)| {
                grant.revision(side) == revision
                    && now < grant.expires_at
                    && grant.expires_at <= expiry
            })
    }

    pub fn check(&self, row: &Entry, fresh: bool) -> TeamResult<()> {
        if row.revoked
            || row.owner != self.binding
            || row.authorized_epoch != self.epoch
            || !self.permits(&row.grant, row.side, fresh)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }
}

pub(super) fn with_owner<T>(
    home: &Path,
    target: &Target,
    host: Option<&SessionHost>,
    create: bool,
    local_administration: bool,
    operation: impl FnOnce(&Owner<'_>, &mut Journal) -> TeamResult<T>,
) -> TeamResult<T> {
    if local_administration && (host.is_some() || create) {
        return Err(TeamError::Denied);
    }
    target
        .with_current_catalog(|catalog, record| {
            let records = RecordStore::new(&target.remote_dir().join("host"));
            let epoch = records.durable_epoch()?;
            let under_epoch = || {
                catalog.with_exact_records(&[record], || {
                    require_local_writer(target)?;
                    let member = target.member();
                    let mut owner = Owner {
                        home,
                        target,
                        epoch,
                        binding: Binding {
                            device: member.device.clone(),
                            membership_revision: member.issued_revision,
                            device_key: member.key_fingerprint,
                        },
                        device_grant: None,
                    };
                    let apply = |owner: &Owner<'_>| {
                        if !owner.live() {
                            return Err(TeamError::Denied);
                        }
                        let mut journal = Journal::open(target, create)?;
                        operation(owner, &mut journal)
                    };
                    // The current local owner can reduce authority and check
                    // accounting after delegation expires. Membership alone
                    // gives no administration rights.
                    if local_administration {
                        require_delegate_owner(target.remote_dir(), member)?;
                        return Ok(apply(&owner));
                    }
                    let device = target.current_delegate_grant()?;
                    owner.device_grant = Some((device.revision, device.expires_at));
                    target.with_current_delegate_grant(
                        epoch,
                        device.revision,
                        device.expires_at,
                        || Ok(apply(&owner)),
                    )
                })
            };
            match host {
                Some(host) => host.with_live_owner_epoch(epoch, under_epoch),
                None => records.with_stable_epoch(epoch.get(), under_epoch),
            }
            .ok_or(HostError::Revoked)?
        })
        .map_err(|_| TeamError::Denied)?
}
