//! A local tool may associate its command future with a write-only observer.
//! Neither the command request nor the resulting job specification carries it.

use std::future::Future;
use std::sync::Arc;

use harw_types::{ContentDigest, WorkId};

/// Diagnostic callback for a started runtime work item and any kernel evidence.
pub type WorkObserver = Arc<dyn Fn(&WorkId, Option<ContentDigest>) + Send + Sync>;

tokio::task_local! {
    static OBSERVER: Option<WorkObserver>;
}

/// Scope the callback to this future only. An unbound nested adapter masks
/// the outer receiver. Detached work does not inherit a task-local binding.
pub async fn with_work_observation<F: Future>(
    observer: Option<WorkObserver>,
    launch: F,
) -> F::Output {
    OBSERVER.scope(observer, launch).await
}

pub(crate) fn current() -> Option<WorkObserver> {
    OBSERVER.try_with(Clone::clone).ok().flatten()
}
