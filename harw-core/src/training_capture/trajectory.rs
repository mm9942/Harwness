//! Explicit owner-side gathering for a single selected, committed turn.
//! The existing ledger and journal remain authoritative. Only the owner
//! can supply independent dispatch and assessment receipts under its lock.
use super::{ClosedCapture, ConsentBinding, ConsentLedger, MAX_TOOLS, Placement, Shape, ToolClass};
use crate::TranscriptStateStore;
use harw_protocol::training::{Correction, Judgment, ToolDisposition, ToolLabel, TrajectorySelection};
use harw_types::{ContentDigest, ToolCallId};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

pub const SCHEMA: &str = "harw.training.trajectory.v1";

/// Owner-only evidence. The receipt must attest the actual executor return
/// before result mapping, or an explicit refusal before dispatch. Omit
/// cancelled, ambiguous, synthetic observer-only or undelivered results.
#[derive(Clone)]
pub struct ToolReceipt {
    pub call: ToolCallId,
    pub tool: ContentDigest,
    pub disposition: ToolDisposition,
    pub placement: Placement,
    pub receipt: ContentDigest,
}

/// The independent reviewer signs the label for this precise execution.
#[derive(Clone)]
pub struct Assessment {
    pub evidence: ContentDigest,
    pub receipt: ContentDigest,
    pub judgment: Judgment,
    pub correction: Correction,
}

/// Owner-local proof for the complete batch. The reviewer uses the same
/// tenant-scoped principal commitment scheme as ConsentBinding::subject.
pub struct ReviewedTurn {
    pub schema: &'static str,
    pub consent: ConsentBinding,
    pub selection: TrajectorySelection,
    pub reviewer: [u8; 32],
    pub expires: Instant,
    pub tools: Vec<(ToolReceipt, Assessment)>,
}

/// Only this projection is suitable for the encrypted candidate body.
/// Keep the versioned source, consent and receipts in owner custody.
#[derive(Serialize)]
pub struct Trajectory {
    schema: &'static str,
    labels: Vec<ToolLabel>,
}

impl Trajectory {
    pub fn labels(&self) -> &[ToolLabel] {
        &self.labels
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatherError {
    Consent,
    Source,
    Evidence,
    Review,
    Storage,
}

/// Trusted storage boundary. Resolve authenticated owner and reviewer,
/// active tenant and user grants, eligible source rights, and all receipt
/// signatures for SCHEMA and this selection under one publication fence.
/// Keep the source and revisions stable through insertion. Invoke project
/// exactly once immediately before committing, reject errors, and recheck
/// both deadlines and revocation at the atomic write. Deduplicate by the
/// owner-scoped source turn across consent renewals. No automatic retry.
pub trait TrajectoryStore {
    fn insert_reviewed(
        &mut self,
        consent: &ConsentBinding,
        selected: &TrajectorySelection,
        consent_deadline: Instant,
        project: impl FnOnce(&ReviewedTurn) -> Result<Trajectory, GatherError>,
    ) -> Result<(), GatherError>;
}

impl ConsentLedger {
    /// Explicit per-turn selection, never called by the event tap. Perform
    /// journal I/O on the owner worker, outside the synchronous turn loop.
    pub fn gather_trajectory(
        &self,
        binding: &ConsentBinding,
        closed: &ClosedCapture,
        journal: &TranscriptStateStore,
        selected: &TrajectorySelection,
        store: &mut impl TrajectoryStore,
    ) -> Result<(), GatherError> {
        let rows = self
            .closed_shapes(binding, closed)
            .ok_or(GatherError::Consent)?;
        let deadline = self
            .entries
            .get(&binding.session)
            .ok_or(GatherError::Consent)?
            .deadline;
        if selected.session.session != binding.session
            || &selected.turn != closed.turn()
            || selected.source.as_bytes() == &[0; 32]
            || selected.plan.is_some_and(|p| p.plan.as_bytes() == &[0; 32])
            || selected.goal.is_some_and(|g| g.goal.as_bytes() == &[0; 32])
        {
            return Err(GatherError::Source);
        }
        let source = self
            .reconcile_closed(binding, closed, journal)
            .map_err(|_| GatherError::Source)?;
        if source.committed_end() != selected.session.committed_end.get() {
            return Err(GatherError::Source);
        }

        store.insert_reviewed(binding, selected, deadline, |review| {
            if &review.consent != binding || self.closed_shapes(binding, closed).is_none() {
                return Err(GatherError::Consent);
            }
            if review.schema != SCHEMA || &review.selection != selected {
                return Err(GatherError::Source);
            }
            if review.reviewer == binding.subject
                || review.reviewer == [0; 32]
                || Instant::now() >= review.expires
            {
                return Err(GatherError::Review);
            }
            let labels = project_labels(rows, closed, review)?;
            if Instant::now() >= review.expires {
                return Err(GatherError::Review);
            }
            if self.closed_shapes(binding, closed).is_none() {
                return Err(GatherError::Consent);
            }
            Ok(Trajectory {
                schema: SCHEMA,
                labels,
            })
        })
    }
}

fn project_labels(
    rows: &[Shape],
    closed: &ClosedCapture,
    review: &ReviewedTurn,
) -> Result<Vec<ToolLabel>, GatherError> {
    if review.tools.is_empty() || review.tools.len() > MAX_TOOLS {
        return Err(GatherError::Evidence);
    }
    let mut receipts = HashSet::from([[0; 32], review.consent.review_receipt]);
    let mut pending = HashMap::new();
    let mut labels = Vec::with_capacity(review.tools.len());
    for row in rows {
        match row {
            Shape::Requested { call, class, .. } => {
                let ordinal = labels.len();
                let (tool, assessment) = review.tools.get(ordinal).ok_or(GatherError::Evidence)?;
                let name = closed.tool_names.get(call).ok_or(GatherError::Evidence)?;
                if &tool.call != call
                    || tool.tool != ContentDigest::of(name.as_bytes())
                    || *class == ToolClass::Other
                    || !receipts.insert(*tool.receipt.as_bytes())
                    || pending.insert(call, tool).is_some()
                {
                    return Err(GatherError::Evidence);
                }
                if assessment.evidence != tool.receipt
                    || !receipts.insert(*assessment.receipt.as_bytes())
                    || matches!(assessment.correction, Correction::Prefer(c)
                        if c == *class || c == ToolClass::Other)
                {
                    return Err(GatherError::Review);
                }
                labels.push(ToolLabel {
                    ordinal: u16::try_from(ordinal).map_err(|_| GatherError::Evidence)?,
                    class: *class,
                    disposition: tool.disposition,
                    placement: tool.placement,
                    judgment: assessment.judgment,
                    correction: assessment.correction,
                });
            }
            Shape::Completed {
                call,
                success,
                placement,
                ..
            } => {
                let tool = pending.remove(call).ok_or(GatherError::Evidence)?;
                let consistent = match tool.disposition {
                    ToolDisposition::Succeeded => *success && *placement != Placement::Unknown,
                    ToolDisposition::Failed => !*success && *placement != Placement::Unknown,
                    ToolDisposition::Refused => !*success && *placement == Placement::Unknown,
                };
                if !consistent || tool.placement != *placement {
                    return Err(GatherError::Evidence);
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() || labels.len() != review.tools.len() {
        return Err(GatherError::Evidence);
    }
    Ok(labels)
}

#[cfg(test)]
mod tests;
