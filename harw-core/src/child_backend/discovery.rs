//! Discovery of the managed child route. A positive probe is inventory.
//! Assignment, live authority and capacity are checked again at dispatch.

use harw_agent_dsl::ir_v2::ChildExecution;

/// Observed reason a requested backend cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// No provider was registered. No call was attempted.
    Absent,
    /// The configured provider cannot currently serve a call.
    Unavailable,
    /// Operator policy disabled this route.
    Disabled,
    /// An authority or identity check explicitly refused the request.
    Denied,
    /// Capacity reported by the owner, never guessed from a timeout.
    Limit { max: usize },
    /// There was no verifiable answer.
    Unknown,
}

/// Advice only. A different authority must separately approve any new route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Register the missing implementation or assign to another owner.
    RequestOwner,
    /// Retry discovery after service restoration.
    Rediscover,
    /// Explicit policy change is needed.
    EnableByPolicy,
    /// No retry or fallback under this authority.
    Stop,
    /// Wait for the live owner to release a slot.
    WaitForSlot,
}

impl Block {
    /// No response state silently routes a job in-process.
    #[must_use]
    pub const fn recovery(self) -> Recovery {
        match self {
            Self::Absent => Recovery::RequestOwner,
            Self::Disabled => Recovery::EnableByPolicy,
            Self::Denied => Recovery::Stop,
            Self::Limit { .. } => Recovery::WaitForSlot,
            Self::Unavailable | Self::Unknown => Recovery::Rediscover,
        }
    }
}

/// An implementation's binding to this exact compiled parent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parent<'a> {
    /// Original bundle digest.
    pub image: &'a str,
    /// Complete verified assignment, not a leaf alias.
    pub assignment: &'a [String],
}

/// Explicit execution choice. In-process execution requires its own declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Run the already configured supervised job provider.
    Managed,
    /// Use the declared in-process controller only.
    InProcess,
}

/// Resolve a demanded edge. A failed probe is never interchangeable with
/// lack of a registration or a request to bypass supervision.
///
/// # Errors
/// Returns the observed block without inferring a substitute owner.
pub fn resolve(
    requested: ChildExecution,
    enabled: bool,
    owner: Option<&dyn super::ChildBackend>,
    parent: Parent<'_>,
) -> Result<Route, Block> {
    if !enabled {
        return Err(Block::Disabled);
    }
    if parent.image.is_empty() || parent.assignment.is_empty() {
        return Err(Block::Unknown);
    }
    match (requested, owner) {
        (ChildExecution::InProcess, None) => Ok(Route::InProcess),
        (ChildExecution::InProcess, Some(_)) => Err(Block::Denied),
        (ChildExecution::Job, None) => Err(Block::Absent),
        (ChildExecution::Job, Some(backend)) => {
            backend.discover_job(parent)?;
            Ok(Route::Managed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::child_backend::{ChildBackend, ChildBackendFuture, ChildIo, ChildRunSpec};

    struct Probe(Result<(), Block>);
    impl ChildBackend for Probe {
        fn discover_job(&self, _: Parent<'_>) -> Result<(), Block> { self.0 }
        fn run<'a>(&'a self, _: ChildRunSpec, _: &'a dyn ChildIo) -> ChildBackendFuture<'a> {
            panic!("discovery cannot start a child")
        }
    }

    #[test]
    fn absent_service_is_not_denial_or_implicit_local_execution() {
        use ChildExecution::{Job, InProcess};
        let ids = ["root".to_owned()];
        let p = Parent { image: "bundle", assignment: &ids };
        assert_eq!(resolve(Job, true, None, p), Err(Block::Absent));
        assert_eq!(Block::Absent.recovery(), Recovery::RequestOwner);
        assert_eq!(resolve(InProcess, true, None, p), Ok(Route::InProcess));
        let ready = Probe(Ok(()));
        assert_eq!(resolve(Job, true, Some(&ready), p), Ok(Route::Managed));
        assert_eq!(resolve(Job, false, Some(&ready), p), Err(Block::Disabled));
        assert_eq!(resolve(InProcess, true, Some(&ready), p), Err(Block::Denied));
        for (error, recovery) in [
            (Block::Limit { max: 4 }, Recovery::WaitForSlot),
            (Block::Disabled, Recovery::EnableByPolicy),
            (Block::Unknown, Recovery::Rediscover),
            (Block::Denied, Recovery::Stop),
            (Block::Unavailable, Recovery::Rediscover),
        ] {
            assert_eq!(resolve(Job, true, Some(&Probe(Err(error))), p), Err(error));
            assert_eq!(error.recovery(), recovery);
        }
    }
}
