//! Projection of already authorized Podman evidence only. Never perform
//! inspection here. The owner validates attempt, scope and freshness before
//! calling. Raw inspect data, object IDs and mount paths stay outside.

use harw_tool_container::{Dimension, Enforcement, Readback};

pub(crate) const DIMENSIONS: [Dimension; 10] = [
    Dimension::Privilege,
    Dimension::Network,
    Dimension::RootFs,
    Dimension::Capabilities,
    Dimension::NoNewPrivileges,
    Dimension::Memory,
    Dimension::Pids,
    Dimension::Mounts,
    Dimension::Timeout,
    Dimension::Identity,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Next {
    /// Which already released evidence covers this single missing fact?
    Ask(Dimension),
    /// No proposed query, including on violation or incomplete identity.
    Abstain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadbackInput {
    /// Indexed by DIMENSIONS. Missing identity is not filled in.
    pub states: [Enforcement; DIMENSIONS.len()],
}

impl ReadbackInput {
    /// Accept only complete plan-level reports. Policy-only verify() has
    /// nine dimensions and cannot attest identity. Reject schema drift.
    pub(crate) fn from_plan(report: &Readback) -> Option<Self> {
        Self::project(report.entries())
    }

    pub(super) fn project(entries: &[(Dimension, Enforcement)]) -> Option<Self> {
        if entries.len() != DIMENSIONS.len() {
            return None;
        }
        let mut states = [Enforcement::Unverifiable; DIMENSIONS.len()];
        for (index, dimension) in DIMENSIONS.iter().enumerate() {
            let (_, value) = entries.iter().find(|(key, _)| key == dimension)?;
            states[index] = *value;
        }
        Some(Self { states })
    }

    /// At most one question. No success, authorization or start verdict.
    pub(crate) fn next(&self) -> Next {
        let mut gap = None;
        for (dimension, state) in DIMENSIONS.into_iter().zip(self.states) {
            match state {
                Enforcement::NotEnforced => return Next::Abstain,
                Enforcement::Unverifiable if dimension == Dimension::Identity || gap.is_some() => {
                    return Next::Abstain;
                }
                Enforcement::Unverifiable => gap = Some(dimension),
                Enforcement::Enforced => {}
            }
        }
        gap.map_or(Next::Abstain, Next::Ask)
    }
}
