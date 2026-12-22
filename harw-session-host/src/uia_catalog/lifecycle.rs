//! One durable writer fence, next to the canonical transcript binding.
//! A handover moves the same authoritative profile and logical node to a new
//! host. It cannot change the membership issuer or create a replica.

use std::{num::NonZeroU64, path::Path};

use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{CatalogEntry, PersonalUiaCatalog, PersonalUiaRecord, VERSION};
use crate::HostError;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersonalUiaState {
    #[default]
    Active,
    Paused,
    /// The last owner can no longer resume this instance. The recipient
    /// starts paused, and only after checking the exact retained transcript.
    Released {
        recipient: ContentDigest,
        checkpoint: ContentDigest,
        released_at: NonZeroU64,
    },
    /// A tombstone, not an instruction to destroy receipts or transcripts.
    Retired,
}

impl PersonalUiaState {
    /// State alone is safe to show in the local inventory. Leave handover
    /// recipients and checkpoint commitments in the operator-only report.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Released { .. } => "released",
            Self::Retired => "retired",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonalUiaLifecycle {
    pub state: PersonalUiaState,
    /// For an imported instance the gateway must hold the local host pin.
    /// No pin is required for a never-migrated installation.
    pub host: Option<ContentDigest>,
    /// The accepting host's epoch excludes every pre-handover reader.
    pub minimum_epoch: Option<NonZeroU64>,
}

impl PersonalUiaLifecycle {
    pub(super) fn is_legacy(&self) -> bool {
        self == &Self::default()
    }

    pub(super) fn validate(&self) -> Result<(), ()> {
        if self.host.is_some() != self.minimum_epoch.is_some() {
            return Err(());
        }
        if let PersonalUiaState::Released {
            recipient,
            released_at,
            ..
        } = self.state
            && (self.host == Some(recipient)
                || self
                    .minimum_epoch
                    .is_some_and(|minimum| released_at < minimum))
        {
            return Err(());
        }
        Ok(())
    }

    #[must_use]
    pub fn visible_at(&self, epoch: NonZeroU64) -> bool {
        matches!(
            self.state,
            PersonalUiaState::Active | PersonalUiaState::Paused
        ) && self.minimum_epoch.is_none_or(|minimum| epoch >= minimum)
    }
}

/// All arguments are supplied by the operator composition under membership
/// and epoch locks. These changes are never deserialized from a client.
#[derive(Clone, Copy, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LifecycleChange {
    Pause,
    Resume,
    Retire,
    Release {
        recipient: ContentDigest,
        checkpoint: ContentDigest,
    },
    Accept {
        checkpoint: ContentDigest,
    },
}

impl PersonalUiaRecord {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.lifecycle.state == PersonalUiaState::Active
    }

    pub fn require_active(&self) -> Result<(), HostError> {
        if self.is_active() {
            Ok(())
        } else {
            Err(HostError::Denied("Personal UIA is not active".into()))
        }
    }

    /// The installed definition, canonical session and host custody are
    /// immutable for the lifetime of a remote lifecycle grant. A model change
    /// or pause does not delegate any change to those bindings.
    pub(crate) fn lifecycle_scope(&self) -> Result<ContentDigest, HostError> {
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.lifecycle/v1",
            &self.instance,
            &self.coordinator_node,
            self.coordinator_key,
            &self.canonical_session,
            &self.definition,
            self.lifecycle.host,
            self.lifecycle.minimum_epoch,
        ))
        .map_err(|_| HostError::Revoked)?;
        Ok(ContentDigest::of(&bytes))
    }

    /// Build the same deterministic successor for preview and publication.
    /// `local` is read from private receiver custody, never from a wire field.
    pub fn lifecycle_successor(
        &self,
        change: LifecycleChange,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<Self, HostError> {
        use PersonalUiaState::{Active, Paused, Released, Retired};
        let mut next = self.clone();
        let state = &self.lifecycle;
        if state.minimum_epoch.is_some_and(|floor| epoch < floor)
            || (!matches!(change, LifecycleChange::Accept { .. })
                && state.host.is_some()
                && state.host != local)
        {
            return Err(HostError::Revoked);
        }
        next.lifecycle.state = match (&state.state, change) {
            (Active, LifecycleChange::Pause) => Paused,
            (Paused, LifecycleChange::Resume) => Active,
            (Paused, LifecycleChange::Retire) => Retired,
            (
                Paused,
                LifecycleChange::Release {
                    recipient,
                    checkpoint,
                },
            ) if local.is_some() && local != Some(recipient) && state.host != Some(recipient) => {
                Released {
                    recipient,
                    checkpoint,
                    released_at: epoch,
                }
            }
            (
                Released {
                    recipient,
                    checkpoint,
                    released_at,
                },
                LifecycleChange::Accept { checkpoint: actual },
            ) if epoch > *released_at && local == Some(*recipient) && actual == *checkpoint => {
                next.lifecycle.host = Some(*recipient);
                next.lifecycle.minimum_epoch = Some(epoch);
                Paused
            }
            _ => {
                return Err(HostError::Denied(
                    "Invalid personal UIA lifecycle transition".into(),
                ));
            }
        };
        next.config_revision = self
            .config_revision
            .checked_add(1)
            .ok_or(HostError::Revoked)?;
        Ok(next)
    }
}

impl PersonalUiaCatalog {
    /// Caller holds the exact owner membership, coordinator and durable
    /// epoch. No ordinary settings write can perform this transition.
    pub fn change_lifecycle(
        &self,
        expected: &PersonalUiaRecord,
        change: LifecycleChange,
        epoch: NonZeroU64,
        local: Option<ContentDigest>,
    ) -> Result<PersonalUiaRecord, HostError> {
        let next = expected.lifecycle_successor(change, epoch, local)?;
        Self::validate_record(&next).map_err(|()| HostError::Revoked)?;
        let name = Self::record_name(&expected.instance)?;
        let bytes = Self::encode(&CatalogEntry {
            version: VERSION,
            record: next.clone(),
        })?;
        let _lock = self.lock(true)?;
        if self
            .read_entry(&expected.instance, Path::new(&name))?
            .as_ref()
            != Some(expected)
        {
            return Err(HostError::Revoked);
        }
        if matches!(change, LifecycleChange::Pause | LifecycleChange::Resume)
            && self
                .custody_guard
                .get()
                .is_some_and(|guard| !guard(expected))
        {
            return Err(HostError::Revoked);
        }
        self.publish(&name, &bytes, Some(expected), &next, Some(epoch))?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests;
