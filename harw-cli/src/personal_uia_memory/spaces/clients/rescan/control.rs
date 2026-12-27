//! One ticket's local cancellation and publication boundary. No authority or
//! network operation is performed while changing page progress.
use super::*;
use std::sync::{
    MutexGuard,
    atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub(super) struct Run {
    cancelled: AtomicBool,
    progress: Mutex<Progress>,
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) counts: Counts,
    started: u32,
    /// A commit may have reached disk even if its answer is uncertain. Such a
    /// run must never acknowledge cancellation with a false zero-write receipt.
    pub(super) sealed: bool,
    pub(super) published: Option<Counts>,
}

impl Run {
    pub(super) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn progress(&self) -> Result<(u32, u32), HostError> {
        let state = self.progress.lock().map_err(|_| unavailable())?;
        Ok((state.counts.completed, state.counts.pages))
    }

    pub(super) fn set_pages(&self, pages: u32, mut counts: Counts) -> Result<(), HostError> {
        let mut state = self.active()?;
        if pages > 4 || state.started != 0 {
            return Err(HostError::Revoked);
        }
        counts.pages = pages;
        counts.completed = 0;
        state.counts = counts;
        Ok(())
    }

    pub(super) fn begin_page(&self, index: u32) -> Result<(), HostError> {
        let mut state = self.active()?;
        if index != state.started || index != state.counts.completed || index >= state.counts.pages
        {
            return Err(HostError::Revoked);
        }
        state.started += 1;
        Ok(())
    }

    /// The HTTP admission is linearized against cancellation. An already
    /// admitted call may finish, but its result is discarded after a cancel.
    pub(super) fn admit_page(&self, index: u32) -> bool {
        self.active()
            .is_ok_and(|state| index == state.counts.completed && state.started == index + 1)
    }

    pub(super) fn page_completed(&self, index: u32) -> Result<(), HostError> {
        let mut state = self.active()?;
        if index != state.counts.completed || state.started != index + 1 {
            return Err(HostError::Revoked);
        }
        state.counts.completed += 1;
        Ok(())
    }

    /// Held only for the final local staging/commit, after authority and
    /// source validation. Currentness checks within it only read the atomic.
    pub(super) fn active(&self) -> Result<MutexGuard<'_, Progress>, HostError> {
        let state = self.progress.lock().map_err(|_| unavailable())?;
        if self.cancelled() || state.sealed || state.published.is_some() {
            return Err(HostError::Revoked);
        }
        Ok(state)
    }

    fn cancelled_counts(state: &Progress) -> Counts {
        Counts {
            added: 0,
            existing: 0,
            cancelled: true,
            ..state.counts
        }
    }

    pub(super) fn cancel(&self) -> Result<(), HostError> {
        let state = self.progress.lock().map_err(|_| unavailable())?;
        if state.published.is_some() {
            return Ok(());
        }
        if state.sealed {
            return Err(unavailable());
        }
        self.cancelled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn result(&self) -> Result<Option<Counts>, HostError> {
        let state = self.progress.lock().map_err(|_| unavailable())?;
        Ok(state
            .published
            .or_else(|| self.cancelled().then(|| Self::cancelled_counts(&state))))
    }

    pub(super) fn finish_empty(&self, mut counts: Counts) -> Result<Counts, HostError> {
        let mut state = self.active()?;
        if state.counts.completed != state.counts.pages {
            return Err(HostError::Revoked);
        }
        counts.completed = state.counts.completed;
        counts.pages = state.counts.pages;
        state.published = Some(counts);
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_during_scanning_or_a_page_discards_every_selection() -> Result<(), HostError> {
        let scanning = Run::default();
        assert_eq!(scanning.progress()?, (0, 0));
        scanning.cancel()?;
        assert!(scanning.set_pages(1, Counts::default()).is_err());
        let cancelled = scanning.result()?.ok_or(HostError::Revoked)?;
        assert!(cancelled.cancelled);
        assert_eq!(
            (
                cancelled.completed,
                cancelled.pages,
                cancelled.added,
                cancelled.existing
            ),
            (0, 0, 0, 0)
        );

        let running = Run::default();
        running.set_pages(
            4,
            Counts {
                scanned: 3,
                existing: 8,
                ..Counts::default()
            },
        )?;
        running.begin_page(0)?;
        assert!(running.admit_page(0));
        running.page_completed(0)?;
        running.begin_page(1)?;
        running.cancel()?;
        assert!(!running.admit_page(1));
        assert!(running.page_completed(1).is_err());
        assert!(running.begin_page(2).is_err());
        assert!(running.active().is_err());
        let result = running.result()?.ok_or(HostError::Revoked)?;
        assert_eq!(
            (
                result.completed,
                result.pages,
                result.added,
                result.existing
            ),
            (1, 4, 0, 0)
        );
        Ok(())
    }

    #[test]
    fn a_reserved_or_uncertain_page_is_never_dispatched_twice() -> Result<(), HostError> {
        let run = Run::default();
        run.set_pages(2, Counts::default())?;
        assert!(run.begin_page(1).is_err());
        run.begin_page(0)?;
        assert!(run.begin_page(0).is_err());
        assert!(run.begin_page(1).is_err());
        assert!(!run.admit_page(1));
        // Only a validated completed result advances the next page.
        run.page_completed(0)?;
        assert!(!run.admit_page(0));
        run.begin_page(1)?;
        run.page_completed(1)?;
        assert_eq!(run.progress()?, (2, 2));
        Ok(())
    }

    #[test]
    fn publication_winner_returns_its_receipt_and_uncertain_commit_is_not_cancelled()
    -> Result<(), HostError> {
        let run = Arc::new(Run::default());
        let mut publication = run.active()?;
        publication.sealed = true;
        let cancel = Arc::clone(&run);
        let thread = std::thread::spawn(move || cancel.cancel());
        publication.published = Some(Counts {
            added: 2,
            completed: 4,
            pages: 4,
            ..Counts::default()
        });
        drop(publication);
        thread.join().map_err(|_| HostError::Revoked)??;
        let result = run.result()?.ok_or(HostError::Revoked)?;
        assert!(!result.cancelled);
        assert_eq!(result.added, 2);

        let uncertain = Run::default();
        uncertain.active()?.sealed = true;
        assert!(uncertain.cancel().is_err());
        assert!(uncertain.result()?.is_none());
        Ok(())
    }
}
