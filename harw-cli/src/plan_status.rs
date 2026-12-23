//! Explicit, short-lived grants for an existing selection. No model tools,
//! fallback catalog, implicit tenant, caller path or job ledger.
mod board;
mod sources;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use harw_protocol::{
    PortError,
    plan_status::{
        GoalStatusV1, KanbanStatusV1, PLAN_STATUS_MAX_SECONDS, PlanStatusReply, PlanStatusRequest,
        PlanStatusV1,
    },
};
use harw_types::{SessionId, TenantId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub goal: Option<String>,
    pub plan: Option<String>,
    pub board: Option<String>,
}

impl Selection {
    fn validate(&self, tenant: Option<&TenantId>) -> Result<(), PortError> {
        if (self.goal.is_none() && self.plan.is_none() && self.board.is_none())
            || (tenant.is_some() && self.board.is_some())
            || [&self.goal, &self.plan, &self.board]
                .into_iter()
                .flatten()
                .any(|id| {
                    id.is_empty()
                        || id.len() > 128
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
                        || id == "."
                        || id == ".."
                })
        {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
}

pub(crate) struct Rows {
    pub digest: String,
    pub goal: Option<GoalStatusV1>,
    pub plan: Option<PlanStatusV1>,
    pub kanban: Option<KanbanStatusV1>,
}

// Never log or derive Debug for a grant. Only its keyed aliases and binding
// cross the port. Remote and local compositions separately bind the principal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub session_id: SessionId,
    pub workspace: PathBuf,
    pub selection: Selection,
    pub digest: String,
    pub alias_key: [u8; 32],
    pub expires_at: Timestamp,
    pub host_epoch: u64,
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, PortError> {
    serde_json::to_vec(value).map_err(|_| PortError::Revoked)
}

fn digest(value: &impl Serialize) -> Result<String, PortError> {
    Ok(blake3::hash(&encode(value)?).to_hex().to_string())
}

fn alias(key: &[u8; 32], kind: &str, id: &str) -> Result<String, PortError> {
    let bytes = encode(&("harw.plan-status.alias/v1", kind, id))?;
    Ok(blake3::keyed_hash(key, &bytes).to_hex()[..16].to_owned())
}

impl Grant {
    pub(crate) fn reply(
        &self,
        request: &PlanStatusRequest,
        rows: Rows,
        principal_binding: &str,
    ) -> Result<PlanStatusReply, PortError> {
        request.validate()?;
        let checked_at = Timestamp::now();
        if self.session_id != request.session_id
            || principal_binding.is_empty()
            || self.host_epoch == 0
            || self.alias_key == [0; 32]
            || self.expires_at <= checked_at
            || self.digest != rows.digest
            || self.selection.goal.is_some() != rows.goal.is_some()
            || self.selection.plan.is_some() != rows.plan.is_some()
            || self.selection.board.is_some() != rows.kanban.is_some()
        {
            return Err(PortError::Revoked);
        }
        let bytes = encode(&(
            "harw.plan-status.binding/v1",
            principal_binding,
            &self.session_id,
            &self.workspace,
            &self.selection,
            &self.digest,
            self.host_epoch,
            self.expires_at,
            request.head,
        ))?;
        let binding = blake3::keyed_hash(&self.alias_key, &bytes)
            .to_hex()
            .to_string();
        let inspect = request.expected_binding.is_some();
        let limit = Timestamp::from_second(
            checked_at
                .as_second()
                .saturating_add(PLAN_STATUS_MAX_SECONDS),
        )
        .map_err(|_| PortError::Revoked)?;
        let reply = PlanStatusReply {
            session_id: self.session_id.clone(),
            head: request.head,
            binding,
            checked_at,
            expires_at: self.expires_at.min(limit),
            goal: if inspect { rows.goal } else { None },
            plan: if inspect { rows.plan } else { None },
            kanban: if inspect { rows.kanban } else { None },
        };
        reply.validate_for(request)?;
        Ok(reply)
    }
}

/// Keep each selected store locked until its projection has been consumed.
pub(crate) fn with_selection<T>(
    home: &Path,
    profile: &str,
    workspace: &Path,
    tenant: Option<&TenantId>,
    selection: &Selection,
    alias_key: &[u8; 32],
    read: impl FnOnce(Rows) -> Result<T, PortError>,
) -> Result<T, PortError> {
    selection.validate(tenant)?;
    if *alias_key == [0; 32] {
        return Err(PortError::Revoked);
    }
    let roots = sources::Roots::pin(home, profile, workspace, selection)?;
    roots.with_rows(selection, tenant, alias_key, |mut rows| {
        board::with_board(
            roots.board.as_ref(),
            selection.board.as_deref(),
            alias_key,
            |kanban, revision| {
                rows.kanban = kanban;
                rows.digest = digest(&(
                    "harw.plan-status.sources/v1",
                    &roots.context,
                    tenant,
                    selection,
                    &rows.digest,
                    revision,
                ))?;
                if sources::Roots::pin(home, profile, workspace, selection)?.context
                    != roots.context
                {
                    return Err(PortError::Revoked);
                }
                read(rows)
            },
        )
    })
}
