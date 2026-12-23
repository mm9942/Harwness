//! Side-effect-free inventory. No evidence, prompt fragments, learned values,
//! counts, observations, trigger IDs or destination data leave the owner path.

use super::*;

#[derive(Default)]
pub(crate) struct ReviewAccess {
    pub(crate) persona: bool,
    pub(crate) controls: bool,
    pub(crate) messages: bool,
    pub(crate) work: bool,
    pub(crate) model: bool,
}

impl Context<'_> {
    pub(super) fn require_policy_owner(
        &self,
        automatic: bool,
        model: bool,
    ) -> Result<(), HostError> {
        if automatic || model {
            crate::personal_uia_grant::require_delegate_owner(
                self.target.remote_dir(),
                self.target.member(),
            )?;
        }
        Ok(())
    }

    /// The registry tier alone decides how long a policy may stand. Call only
    /// under the current remote policy guard.
    pub(super) fn owner_device(&self) -> Result<bool, HostError> {
        let device = crate::personal_uia_grant::active_device(
            self.target.remote_dir(),
            self.target.member(),
        )?;
        Ok(device.tier == harw_types::PermissionTier::Owner)
    }

    fn access(&self) -> Result<ReviewAccess, HostError> {
        let (base, config) = installed_persona_base(self.home, self.target, self.record)?;
        let base = base.governed_by(&self.snapshot.fields);
        let mut access = ReviewAccess {
            persona: true,
            controls: true,
            ..Default::default()
        };
        for candidate in &self.state.policies {
            if candidate.remaining == 0
                || !base.permits_learning(candidate.slot.field, candidate.mode == Mode::Automatic)
            {
                continue;
            }
            // Even the presence of a policy for another device is private.
            let Ok(policy) = self.authorized(candidate.slot, Ok) else {
                continue;
            };
            if policy.slot.work() {
                access.work = true;
                access.model |= policy.allow_model
                    && processor(&config, self.directory, self.record).is_ok_and(|route| {
                        Some(ContentDigest::of(route.as_bytes())) == policy.processor
                    });
            } else {
                access.messages = true;
            }
        }
        Ok(access)
    }
}

pub(crate) fn review_access(home: &Path, target: &Target) -> Result<ReviewAccess, HostError> {
    target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
        let (snapshot, state) = store::peek_learning(directory, record)?;
        Context {
            home,
            target,
            directory,
            catalog,
            record,
            epoch,
            snapshot,
            state,
        }
        .access()
    })
}
