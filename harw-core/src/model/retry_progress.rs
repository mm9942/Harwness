//! Numeric progress for a rate-limit wait in an observed model call.

use std::{
    future::Future,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

tokio::task_local! {
    static RETRY_PROGRESS: Option<ModelRetryProgress>;
    /// Observer for the summary calls of compactions inside the current leg.
    static COMPACTION_PROGRESS: ModelRetryProgress;
}

/// A local observer installed on a single turn's provider calls, on the
/// summary calls of compactions, or on both. It carries neither provider
/// response content nor estimated or measured usage.
#[derive(Clone, Default)]
pub struct ModelRetryProgress(Arc<Mutex<Option<Arc<RetryWindow>>>>);

struct RetryWindow {
    started: Instant,
    delay: Duration,
}

impl ModelRetryProgress {
    /// Remaining time while the tracked retry sleeper is still pending.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|window| window.delay.saturating_sub(window.started.elapsed()))
    }

    /// Observe one direct model call. Turn-driven callers use TurnControl.
    pub async fn observe<F: Future>(&self, future: F) -> F::Output {
        scope(Some(self.clone()), future).await
    }

    /// Observe the summary calls of every compaction that runs inside `future`,
    /// in a turn or on its own. Ordinary model calls keep their own observer.
    pub async fn observe_compactions<F: Future>(&self, future: F) -> F::Output {
        COMPACTION_PROGRESS.scope(self.clone(), future).await
    }
}

pub(super) async fn scope<F: Future>(progress: Option<ModelRetryProgress>, future: F) -> F::Output {
    RETRY_PROGRESS.scope(progress, future).await
}

/// The observer set by [`ModelRetryProgress::observe_compactions`], if any.
pub(super) fn of_compactions() -> Option<ModelRetryProgress> {
    COMPACTION_PROGRESS.try_with(Clone::clone).ok()
}

/// Dropping this guard clears the exact wait, including if a parent cancels
/// and drops the provider future without polling it again.
#[must_use]
pub struct ModelRetryWait {
    progress: ModelRetryProgress,
    window: Arc<RetryWindow>,
}

impl Drop for ModelRetryWait {
    fn drop(&mut self) {
        let mut active = self
            .progress
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|window| Arc::ptr_eq(window, &self.window))
        {
            *active = None;
        }
    }
}

/// Report a provider retry only while that call's actual wait is in effect.
#[must_use]
pub fn begin_rate_limit_wait(delay: Duration) -> Option<ModelRetryWait> {
    let progress = RETRY_PROGRESS.try_with(Clone::clone).ok().flatten()?;
    let window = Arc::new(RetryWindow {
        started: Instant::now(),
        delay,
    });
    *progress.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&window));
    Some(ModelRetryWait { progress, window })
}
