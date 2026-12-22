//! Ordered local policy, membership, epoch, catalog, delegation and owner
//! journal fences. Never hold these while dialing or awaiting another node.
use std::{num::NonZeroU64, path::Path};

use harw_plan_bridge::team_contribution::{TeamError, TeamResult};
use harw_protocol::internal_probe::peer_work::{Action, State};
use harw_session_host::{HostError, SessionHost, uia_catalog::PolicyScope};
use jiff::Timestamp;

use super::super::{RecordStore, Target, matches_record};
use super::{
    Side,
    grant::Grant,
    journal::{Binding, Entry, Journal},
};
use crate::{
    personal_uia_cycle::require_local_writer, personal_uia_grant::require_delegate_owner,
    personal_uia_policy,
};

pub(super) struct Owner<'a> {
    home: &'a Path,
    target: &'a Target,
    pub binding: Binding,
    pub epoch: NonZeroU64,
    device_grant: Option<(NonZeroU64, Timestamp)>,
}

/// Whether a grant still counts in this epoch of its coordinator. After a
/// restart only one that lasts until revoked may start something new.
pub(super) fn admits_epoch(grant: &Grant, side: Side, epoch: NonZeroU64, fresh: bool) -> bool {
    let approved = grant.party(side).instance.coordinator.epoch;
    approved == epoch || (approved < epoch && (!fresh || grant.survives_restart()))
}

impl<'a> Owner<'a> {
    pub fn new(home: &'a Path, target: &'a Target, epoch: NonZeroU64) -> Self {
        let member = target.member();
        Self {
            home,
            target,
            epoch,
            binding: Binding {
                device: member.device.clone(),
                membership_revision: member.issued_revision,
                device_key: member.key_fingerprint,
            },
            device_grant: None,
        }
    }

    // Called with policy, membership, epoch and catalog held in that order.
    // The exact delegation bundle also requires ObserveActivity.
    pub fn with_delegation<T>(
        mut self,
        operation: impl FnOnce(&Self) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let device = self.target.current_delegate_grant()?;
        self.device_grant = Some((device.revision, device.expires_at));
        self.target.with_current_delegate_grant(
            self.epoch,
            device.revision,
            device.expires_at,
            || operation(&self),
        )
    }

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
            && admits_epoch(grant, side, self.epoch, fresh)
            && self.device_grant.is_some_and(|(revision, expiry)| {
                grant.revision(side) == revision
                    && now < grant.expires_at
                    && grant.expires_at <= expiry
            })
    }

    pub fn check(&self, row: &Entry, fresh: bool) -> TeamResult<()> {
        let authorized = if row.grant.survives_restart() {
            row.authorized_epoch <= self.epoch
        } else {
            row.authorized_epoch == self.epoch
        };
        if row.revoked
            || row.owner != self.binding
            || !authorized
            || !self.permits(&row.grant, row.side, fresh)
        {
            return Err(TeamError::Denied);
        }
        Ok(())
    }

    /// Refuse an admission that could place work while the owner's pause or
    /// policy refuses new work. A placed or settled occurrence is only reported again. The caller
    /// runs inside `with_owner`, which holds the catalog lock.
    pub fn check_new_work(&self, row: &Entry, action: Action) -> TeamResult<()> {
        if action == Action::Admit
            && matches!(
                row.status(),
                State::Unseen | State::Waiting | State::Reserved
            )
        {
            self.require_new_work().map_err(|_| TeamError::Denied)?;
        }
        Ok(())
    }

    /// Whether the owner's pause or policy refuses new work. An unreadable
    /// state counts as paused. The same lock is required as for [`Self::check_new_work`].
    pub fn paused(&self) -> bool {
        self.require_new_work().is_err()
    }

    /// Work for another person's assistant names neither a local project nor a
    /// session, so a policy with such a list refuses it.
    fn require_new_work(&self) -> Result<(), HostError> {
        self.target.require_new_work()?;
        personal_uia_policy::require_work(self.target, PolicyScope::default())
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
                    let owner = Owner::new(home, target, epoch);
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
                        require_delegate_owner(target.remote_dir(), target.member())?;
                        return Ok(apply(&owner));
                    }
                    owner.with_delegation(|owner| Ok(apply(owner)))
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
