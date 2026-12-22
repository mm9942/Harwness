//! Stable, sanitized SDK classification of an opted-in route transition.

use std::fmt;

use crate::RemoteConnectError;

/// A managed route could not prove its exact durable transition.
///
/// This value preserves the SDK's clone/equality contract without retaining
/// transport implementation errors, endpoint details, or credential material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RolloverFailure {
    /// The persisted or received record is malformed.
    Invalid,
    /// The record differs from independently trusted enrollment.
    Scope,
    /// The independently pinned locator signature did not verify.
    Signature,
    /// The signed record is outside its live window.
    Expired,
    /// The generation or compare-and-set fence changed.
    Stale,
    /// Another transition owns this reservation.
    Conflict,
    /// The private journal is unavailable or invalid.
    Storage,
    /// Reconcile the original journal before attempting further work.
    OutcomeUncertain,
    /// A signed recovery is durable but waits for proof on its final candidate.
    RecoveryPending,
    /// The bounded retained history is full, or a recovery bundle exceeds its limits.
    Capacity,
    /// The exact authenticated candidate publication was not proven.
    Probe,
    /// The controller did not confirm the durable stage receipt.
    StageUnconfirmed,
    /// The commit is durable locally, but its controller acknowledgment is unconfirmed.
    CommitUnconfirmed,
    /// This transport does not support verified rollover.
    Unsupported,
    /// The independently retained checkpoint could not be verified.
    Checkpoint,
    /// A sanitized transport stage and classification.
    Connect(RemoteConnectError),
    /// A failure outside this SDK version's vocabulary.
    Unknown,
}

impl From<harw_session_remote::rollover::RolloverError> for RolloverFailure {
    fn from(error: harw_session_remote::rollover::RolloverError) -> Self {
        use harw_session_remote::rollover::RolloverError as Source;
        match error {
            Source::Invalid => Self::Invalid,
            Source::Scope => Self::Scope,
            Source::Signature => Self::Signature,
            Source::Expired => Self::Expired,
            Source::Stale => Self::Stale,
            Source::Conflict => Self::Conflict,
            Source::Storage => Self::Storage,
            Source::OutcomeUncertain => Self::OutcomeUncertain,
            Source::RecoveryPending => Self::RecoveryPending,
            Source::Capacity => Self::Capacity,
            Source::Probe => Self::Probe,
            Source::StageUnconfirmed => Self::StageUnconfirmed,
            Source::CommitUnconfirmed => Self::CommitUnconfirmed,
            Source::Unsupported => Self::Unsupported,
            Source::Checkpoint => Self::Checkpoint,
            Source::Connect(error) => Self::Connect(RemoteConnectError::from_failure(error)),
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for RolloverFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Invalid => "invalid rollover record",
            Self::Scope => "rollover differs from trusted enrollment",
            Self::Signature => "locator signature did not verify",
            Self::Expired => "rollover record expired",
            Self::Stale => "rollover lost its generation or update fence",
            Self::Conflict => "rollover reservation is already owned",
            Self::Storage => "rollover storage unavailable",
            Self::OutcomeUncertain => "rollover outcome uncertain; reconcile the original journal",
            Self::RecoveryPending => "rollover recovery waits for proof on its final candidate",
            Self::Capacity => "rollover history or recovery bundle exceeds its limit",
            Self::Probe => "candidate publication was not proven",
            Self::StageUnconfirmed => "controller did not confirm the durable stage receipt",
            Self::CommitUnconfirmed => {
                "commit is durable locally but its controller acknowledgment is unconfirmed"
            }
            Self::Unsupported => "verified rollover is unsupported",
            Self::Checkpoint => "independent rollover checkpoint did not verify",
            Self::Connect(error) => return write!(f, "{error}"),
            Self::Unknown => "unclassified rollover failure",
        };
        f.write_str(message)
    }
}

impl std::error::Error for RolloverFailure {}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_session_remote::rollover::{ManagedStatusStage, RolloverError as Source};

    #[test]
    fn unconfirmed_transitions_keep_distinct_classes() {
        let mut texts = std::collections::BTreeSet::new();
        for (source, expected) in [
            (Source::RecoveryPending, RolloverFailure::RecoveryPending),
            (Source::StageUnconfirmed, RolloverFailure::StageUnconfirmed),
            (
                Source::CommitUnconfirmed,
                RolloverFailure::CommitUnconfirmed,
            ),
            (Source::OutcomeUncertain, RolloverFailure::OutcomeUncertain),
            // Owner-only stages stay outside the SDK vocabulary.
            (
                Source::ManagedStatus(ManagedStatusStage::OwnerRead),
                RolloverFailure::Unknown,
            ),
        ] {
            let failure = RolloverFailure::from(source);
            assert_eq!(failure, expected);
            let text = failure.to_string();
            assert!(!text.is_empty());
            assert!(texts.insert(text));
        }
    }
}
