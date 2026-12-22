//! Owner settings of one personal conversation: the purpose and the
//! restriction of an ordinary message, and other models for approved work and
//! for reflection. They have a revision of their own and never change the
//! catalog record, a grant or a limit. The daily limits belong to the policy
//! of the assistant. This module only shows them and reserves for one reply.

mod remote;
mod storage;
#[cfg(test)]
mod tests;
mod turn;

use std::{fs::File, os::fd::AsFd as _, path::Path};

use harw_config::ResolvedConfig;
use harw_fsutil::open_dir_at;
use harw_protocol::uia::{
    AssistantChatRoute, AssistantModelChoice, AssistantTurnPurpose, AssistantTurnRestriction,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};

pub(crate) use remote::{Served, install};
pub(crate) use storage::Settings;
pub(crate) use turn::{PersonalTurnUsage, TurnBudget, TurnRefusal, reserve_turn};

use crate::{
    personal_uia_model::approved_choice,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::{personal_uia::load_profile, remote_state_dir_for_profile},
};

fn unavailable() -> HostError {
    HostError::Denied("Die Gesprächseinstellungen sind nicht verfügbar.".into())
}

/// The settings which hold now. A damaged file is an error, because it may
/// have held a restriction.
pub(crate) fn current(dir: &File, record: &PersonalUiaRecord) -> Result<Settings, HostError> {
    storage::read(dir, &record.instance)
}

fn model_route(choice: &AssistantModelChoice) -> Result<PersonalUiaModelRoute, HostError> {
    crate::personal_uia_model::model_route(&choice.provider, &choice.model)
        .map_err(|_| unavailable())
}

fn own_route(route: &AssistantChatRoute) -> Result<Option<PersonalUiaModelRoute>, HostError> {
    match route {
        AssistantChatRoute::FollowAssistant {} => Ok(None),
        AssistantChatRoute::Model { choice } => model_route(choice).map(Some),
    }
}

/// The model for newly approved work. None follows the assistant. The caller
/// still proves the menu and the destination before it uses the route.
pub(crate) fn worker_route(
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<Option<PersonalUiaModelRoute>, HostError> {
    own_route(&current(dir, record)?.worker)
}

/// The one route for every step of reflection. An own model which is no longer
/// approved is refused. It never falls back to the model of the assistant,
/// because the owner chose another processor.
pub(crate) fn reflection_route(
    config: &ResolvedConfig,
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<PersonalUiaModelRoute, HostError> {
    let Some(route) = own_route(&current(dir, record)?.reflection)? else {
        return record.model_route.clone().ok_or(HostError::Revoked);
    };
    let policy = record.profile_policy.as_ref().ok_or(HostError::Revoked)?;
    approved_choice(config, policy, &route)
        .map(|selected| selected.route)
        .map_err(|_| HostError::Revoked)
}

/// What an ordinary message uses when it says nothing else itself.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TurnDefaults {
    pub(crate) purpose: Option<AssistantTurnPurpose>,
    pub(crate) restriction: Option<AssistantTurnRestriction>,
}

impl TurnDefaults {
    /// The stricter one wins. A message can never lift a stored restriction.
    pub(crate) fn restricted(
        self,
        requested: Option<AssistantTurnRestriction>,
    ) -> Option<AssistantTurnRestriction> {
        match (self.restriction, requested) {
            (Some(stored), Some(requested)) if requested.covers(stored) => Some(requested),
            (Some(stored), _) => Some(stored),
            (None, requested) => requested,
        }
    }
}

/// An error must refuse the turn: the unreadable file may have held a
/// restriction.
pub(crate) fn turn_defaults(
    dir: &File,
    record: &PersonalUiaRecord,
) -> Result<TurnDefaults, HostError> {
    let settings = current(dir, record)?;
    Ok(TurnDefaults {
        purpose: settings.default_purpose,
        restriction: settings.restriction,
    })
}

/// [`turn_defaults`] for a caller which knows only the home directory. A
/// missing instance directory is an error and is never created.
pub(crate) fn turn_defaults_at(
    home: &Path,
    record: &PersonalUiaRecord,
) -> Result<TurnDefaults, HostError> {
    let key = &record.instance;
    let profile = harw_home::active_profile_name(home);
    let remote = remote_state_dir_for_profile(home, &profile).map_err(|_| HostError::NotFound)?;
    let remote = open_private(&remote)?;
    let slot = load_profile(&remote)?.slot(key).ok_or(HostError::NotFound)?;
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    turn_defaults(&slot.open_root(&state, key)?, record)
}
