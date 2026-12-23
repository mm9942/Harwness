//! Independently reviewed exposure of existing project Goal and Plan stores.
//! The notebook contains only the grant. Project data, history, approvals
//! and execution rights remain with their original stores.

mod change;
mod selection;
mod view;

use std::{num::NonZeroU64, path::PathBuf};

use harw_ops::workbench::agenda::Binding;
use harw_session_host::HostError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroize;

use super::{
    Owner, Session,
    commands::{Access, confirmed},
    denied, digest, unavailable,
};

pub(super) use selection::Selection;

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    /// Ohne Auswahl nur die derzeitige Gerätefreigabe anzeigen.
    #[arg(long, value_enum)]
    access: Option<Access>,
    /// Lokaler Projektordner. Standard ist das aktuelle Verzeichnis.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Aktives Ziel des Mandanten im Projekt freigeben.
    #[arg(long)]
    goal: bool,
    /// Aktiven Plan und Aufgabentexte dieses Mandanten freigeben.
    #[arg(long)]
    plan: bool,
    /// Bestätigte Vorschläge aus dem Gespräch dürfen neue, nur vorgeschlagene Pläne anlegen. Braucht --plan und --access edit.
    #[arg(long)]
    new_plans: bool,
    /// Bestätigt die Vorschau einschließlich Projekt und aller Revisionen.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub(super) binding: Binding,
    pub(super) revision: NonZeroU64,
    pub(super) writable: bool,
    /// Whether a confirmed proposal may create a new plan in this project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) new_plans: bool,
    pub(super) config_revision: NonZeroU64,
    pub(super) epoch: NonZeroU64,
    pub(super) selection: Selection,
    // Independent entropy per grant protects aliases and short-lived reviews.
    key: [u8; 32],
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

pub(super) fn valid(grants: &[Grant], enrolled: &[Binding], revision: u64) -> bool {
    grants.len() <= enrolled.len()
        && grants.iter().enumerate().all(|(index, grant)| {
            grant.revision.get() > grant.binding.enrollment
                && grant.revision.get() <= revision
                && enrolled.contains(&grant.binding)
                && !grants[..index]
                    .iter()
                    .any(|other| other.binding.device == grant.binding.device)
                && grant.key != [0; 32]
                && grant.selection.valid()
        })
}

pub(super) fn manage(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    args: Args,
) -> Result<Value, HostError> {
    let previous = session
        .state
        .planning
        .iter()
        .find(|row| &row.binding == binding);
    let prior = previous.map_or(Access::Off, |row| {
        if row.writable {
            Access::Edit
        } else {
            Access::Read
        }
    });
    let selecting = args.goal || args.plan;
    if selecting != matches!(args.access, Some(Access::Read | Access::Edit))
        || (args.workspace.is_some() && !selecting)
        || (args.access.is_none() && args.confirm.is_some())
    {
        return Err(denied(
            "Für read oder edit mindestens --goal oder --plan wählen. Zum Entziehen nur --access off verwenden.",
        ));
    }
    if args.new_plans && !(args.plan && args.access == Some(Access::Edit)) {
        return Err(denied("--new-plans braucht --plan und --access edit."));
    }
    let Some(next) = args.access else {
        return Ok(json!({
            "state":"unchanged", "configured_access":prior, "sharing_revision":previous.map(|row| row.revision),
            "expires_at":owner.grant.expires_at, "current":previous.is_some_and(|row| {
                row.config_revision == owner.record.config_revision && row.epoch == owner.epoch
                    && row.selection.live(owner.home, owner.target.profile_name(), &owner.record.instance.scope.tenant)
            }),
        }));
    };
    let selection = if selecting {
        let cwd = match args.workspace {
            Some(path) => path,
            None => std::env::current_dir()?,
        };
        Some(Selection::capture(owner, &cwd, args.goal, args.plan)?)
    } else {
        None
    };
    let revision = NonZeroU64::new(session.next_revision()?).ok_or(HostError::Revoked)?;
    let token = digest(&(
        "harw.personal-uia.planning.grant/v1",
        binding,
        owner.record,
        owner.epoch,
        previous.map(|grant| grant.revision),
        revision,
        next,
        &selection,
        args.new_plans,
    ))?;
    if !confirmed(args.confirm.as_deref(), token)? {
        let preview = selection
            .as_ref()
            .map(|selected| selected.preview(owner))
            .transpose()?;
        return Ok(json!({
            "state":"preview","confirmation":token, "device":binding.device,
            "current":prior,"access":next, "expires_at":owner.grant.expires_at,
            "project":preview, "only_reviewed_revisions":true,
            "allow_edit_draft_goal_or_unassigned_proposed_draft_task":next==Access::Edit,
            "allow_block_active_goal_or_unassigned_ready_or_draft_task":next==Access::Edit,
            "allow_create_proposed_plan":args.new_plans,
            "allow_start_or_approve":false, "model_access":false
        }));
    }
    session
        .state
        .planning
        .retain(|grant| &grant.binding != binding);
    if let Some(selected) = &selection {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| unavailable())?;
        session.state.planning.push(Grant {
            binding: binding.clone(),
            revision,
            writable: next == Access::Edit,
            new_plans: args.new_plans,
            config_revision: owner.record.config_revision,
            epoch: owner.epoch,
            selection: selected.clone(),
            key,
        });
        key.zeroize();
    }
    let mut save = || {
        session.save_guarded(owner.grant.expires_at, None, || {
            owner.require_live(owner.grant.expires_at).is_ok()
                && selection.as_ref().is_none_or(|selected| {
                    selected.context_current(owner.home, owner.target.profile_name())
                })
        })
    };
    if let Some(selected) = &selection {
        selected.while_current(
            owner.home,
            owner.target.profile_name(),
            &owner.record.instance.scope.tenant,
            save,
        )??;
    } else {
        (save)()?;
    }
    Ok(json!({
        "state":"applied","access":next,"sharing_revision":selection.is_some().then_some(revision),
        "expires_at":owner.grant.expires_at,
    }))
}
