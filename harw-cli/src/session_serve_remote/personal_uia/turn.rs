//! Seam around one foreground turn. Each feature owns one file below and
//! needs no change in the submission. All files are empty mount points until
//! their feature exists.

mod assistant_requests;
mod checkpoint;
mod contact;
mod defense;
mod intents;
mod lessons;
mod memory;
mod metrics;
mod notes;
mod remember;
mod setup;
mod topic_recall;
mod working_context;

use std::{num::NonZeroU64, path::PathBuf, pin::Pin, sync::Arc};

use harw_local_host::personal_uia::PersonalForegroundMessage;
use harw_protocol::PortError;
use harw_runtime::{PersonalUiaComposer, personal_data::PersonalDataSection};
use harw_session_host::{AssistantAdmission, HostConnection};
use harw_types::ItemId;

use super::submission::Submission;

/// Blocking work that yields one data section. `Ok(None)` leaves the section
/// out, an error refuses the turn before anything is sent or stored.
pub(super) type Preparation =
    Box<dyn FnOnce() -> Result<Option<PersonalDataSection>, PortError> + Send>;

/// Work after the committed pair. It must handle its own failures, because
/// the conversation is already stored.
pub(super) type FollowUp =
    Box<dyn FnOnce(Committed) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// The durable message pair of one completed turn.
#[derive(Clone)]
pub(super) struct Committed {
    pub(super) home: PathBuf,
    pub(super) admission: AssistantAdmission,
    pub(super) config_revision: NonZeroU64,
    pub(super) user_message: ItemId,
    pub(super) assistant_message: ItemId,
}

type Prepare = fn(
    &Submission,
    &PersonalUiaComposer,
    &Arc<HostConnection>,
    &AssistantAdmission,
    &PersonalForegroundMessage,
) -> Option<Preparation>;
type Listen = fn(&Submission, &PersonalForegroundMessage) -> Option<FollowUp>;

const BEFORE: [Prepare; 12] = [
    metrics::prepare,
    checkpoint::prepare,
    topic_recall::prepare,
    working_context::prepare,
    memory::prepare,
    lessons::prepare,
    notes::prepare,
    setup::prepare,
    defense::prepare,
    contact::prepare,
    assistant_requests::prepare,
    intents::prepare,
];
const AFTER: [Listen; 4] = [
    intents::listen,
    remember::listen,
    contact::listen,
    metrics::listen,
];

/// Bind each data section to this turn. This stays synchronous, because the
/// composer is not `Sync` and no borrow of it may cross an await.
pub(super) fn prepare(
    submission: &Submission,
    composer: &PersonalUiaComposer,
    connection: &Arc<HostConnection>,
    admission: &AssistantAdmission,
    message: &PersonalForegroundMessage,
) -> Vec<Preparation> {
    BEFORE
        .into_iter()
        .filter_map(|prepare| prepare(submission, composer, connection, admission, message))
        .collect()
}

/// Read the prepared sections in order. Without any there is no blocking work.
pub(super) async fn open(
    preparations: Vec<Preparation>,
) -> Result<Vec<PersonalDataSection>, PortError> {
    let mut sections = Vec::new();
    for preparation in preparations {
        let section = tokio::task::spawn_blocking(preparation)
            .await
            .map_err(|_| PortError::Denied("personal data section unavailable".into()))??;
        sections.extend(section);
    }
    Ok(sections)
}

/// Let each feature look at the message before the turn consumes it.
pub(super) fn listen(
    submission: &Submission,
    message: &PersonalForegroundMessage,
) -> Vec<FollowUp> {
    AFTER
        .into_iter()
        .filter_map(|listen| listen(submission, message))
        .collect()
}

/// Run the follow-ups of one stored pair in order.
pub(super) async fn after_commit(follow_ups: Vec<FollowUp>, committed: Committed) {
    for follow_up in follow_ups {
        follow_up(committed.clone()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_absent_section_is_left_out_and_a_failed_one_refuses_the_turn() {
        let absent = || -> Preparation { Box::new(|| Ok(None)) };
        let failed: Preparation = Box::new(|| Err(PortError::Revoked));
        for preparations in [Vec::new(), vec![absent(), absent()]] {
            assert!(
                open(preparations)
                    .await
                    .is_ok_and(|sections| sections.is_empty())
            );
        }
        assert!(matches!(
            open(vec![absent(), failed]).await,
            Err(PortError::Revoked)
        ));
    }
}
