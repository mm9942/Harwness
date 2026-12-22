//! Device authority for remote scheduling is separate from sharing notes.
//! Replacing the underlying share revokes controls and the reminders it
//! authorized. No change to a research source or budget can be delegated here.
use harw_ops::workbench::agenda::{Action, Binding, Status};
use harw_session_host::HostError;
use harw_types::WorkId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU64;
use zeroize::Zeroize;

use super::{
    Owner, Session, commands::confirmed, denied, digest, scheduler, store::State, unavailable,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
enum Access {
    On,
    Off,
}

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Ohne Auswahl nur den aktuellen Freigabestand anzeigen.
    #[arg(long, value_enum)]
    access: Option<Access>,
    /// Bestätigt genau die vorher geprüfte Gerätefreigabe.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) binding: Binding,
    pub(super) revision: NonZeroU64,
    pub(super) config_revision: NonZeroU64,
    pub(super) notebook_revision: NonZeroU64,
    pub(super) reminders: Vec<WorkId>,
    pub(super) key: [u8; 32],
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

pub(super) fn valid(state: &State, revision: u64) -> bool {
    state.scheduling.len() <= state.sharing.len()
        && state.scheduling.iter().enumerate().all(|(index, grant)| {
            grant.revision.get() <= revision
                && grant.revision > grant.notebook_revision
                && grant.key != [0; 32]
                && !state.scheduling[..index]
                    .iter()
                    .any(|other| other.binding.device == grant.binding.device)
                && state.sharing.iter().any(|row| {
                    row.binding == grant.binding && row.revision == grant.notebook_revision
                })
                && grant.reminders.len() <= state.agenda.entries.len()
                && grant.reminders.iter().enumerate().all(|(position, id)| {
                    !grant.reminders[..position].contains(id)
                        && state.agenda.find(id).is_some_and(|row| {
                            row.binding == grant.binding
                                && matches!(row.plan.action, Action::Reminder)
                        })
                })
        })
}

pub(super) fn withdraw(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
) -> Result<(), HostError> {
    if let Some(grant) = session
        .state
        .scheduling
        .iter()
        .find(|row| &row.binding == binding)
    {
        for id in &grant.reminders {
            let row = session
                .state
                .agenda
                .find_mut(id)
                .ok_or(HostError::Revoked)?;
            if row.status.active() || row.wake().is_some() || row.reservation.is_some() {
                scheduler::invalidate(owner, row, Status::Revoked)?;
            }
        }
    }
    session
        .state
        .scheduling
        .retain(|row| &row.binding != binding);
    Ok(())
}

pub(super) fn manage(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    args: Args,
) -> Result<Value, HostError> {
    let share = session
        .state
        .sharing
        .iter()
        .find(|row| &row.binding == binding)
        .map(|row| row.revision);
    let prior = session
        .state
        .scheduling
        .iter()
        .find(|row| &row.binding == binding);
    let current = prior.is_some_and(|grant| grant.config_revision == owner.record.config_revision);
    if args.access.is_none() && args.confirm.is_some() {
        return Err(denied(
            "Für die Bestätigung muss eine Änderung ausgewählt sein.",
        ));
    }
    if args.access.is_none()
        || (args.access == Some(Access::On) && current)
        || (args.access == Some(Access::Off) && prior.is_none())
    {
        return Ok(json!({
            "state":"unchanged","enabled":current,"sharing_revision":prior.map(|row|row.revision),
            "expires_at":owner.grant.expires_at,
        }));
    }
    let next = args.access.ok_or(HostError::Revoked)?;
    if next == Access::On && share.is_none() {
        return Err(denied(
            "Dieses Gerät zuerst mit share --access read oder edit freigeben.",
        ));
    }
    let revision = NonZeroU64::new(session.next_revision()?).ok_or(HostError::Revoked)?;
    let token = digest(&(
        "harw.personal-uia.scheduling.grant/v1",
        binding,
        owner.record,
        owner.epoch,
        prior.map(|grant| grant.revision),
        share,
        revision,
        next,
    ))?;
    if !confirmed(args.confirm.as_deref(), token)? {
        return Ok(json!({
            "state":"preview","device":binding.device,"access":next,
            "confirmation":token,"expires_at":owner.grant.expires_at,
            "revokes_previous_pending_reminders":prior.is_some(),
            "allowed":if next==Access::On {
                vec!["plain_owner_note_one_shot_to_same_device","snooze_reminder_later","pause","cancel"]
            } else {Vec::<&str>::new()},
            "active_or_publishing_job_controls":"local_operator_only",
            "model_access":false,"remote_research":false,"resume":false,"allow_other_recipients":false,
        }));
    }
    withdraw(owner, session, binding)?;
    if next == Access::On {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| unavailable())?;
        session.state.scheduling.push(Grant {
            binding: binding.clone(),
            revision,
            config_revision: owner.record.config_revision,
            notebook_revision: share.ok_or(HostError::Revoked)?,
            reminders: Vec::new(),
            key,
        });
        key.zeroize();
    }
    session.save_guarded(owner.grant.expires_at, None, || {
        owner.require_live(owner.grant.expires_at).is_ok()
    })?;
    Ok(json!({
        "state":"applied","enabled":next==Access::On,"sharing_revision":(next==Access::On).then_some(revision),
        "expires_at":owner.grant.expires_at,
    }))
}
