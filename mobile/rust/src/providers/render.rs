//! A generated revision names one in-memory result on exactly one permit.
//! Neither that number nor a matching source frame authorizes a DOM write.
use super::{local_translation::unavailable, MobileError};
use std::sync::{Mutex, atomic::{AtomicU64, Ordering}};

static NEXT_RENDER: AtomicU64 = AtomicU64::new(1);

enum State<T> {
    Empty,
    Sealed(u64, T),
    Checking,
    Retired,
}

pub(super) struct RenderGate<T>(Mutex<State<T>>);

impl<T> RenderGate<T> {
    pub(super) fn new() -> Self {
        Self(Mutex::new(State::Empty))
    }

    pub(super) fn seal(&self, result: T) -> Result<u64, MobileError> {
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        if !matches!(*state, State::Empty) {
            return Err(unavailable());
        }
        let revision = NEXT_RENDER.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |n| n.checked_add(1)).map_err(|_| unavailable())?;
        *state = State::Sealed(revision, result);
        Ok(revision)
    }

    pub(super) fn retire(&self) {
        if let Ok(mut state) = self.0.lock() {
            *state = State::Retired;
        }
    }

    // Consume on mismatch. Never hold the lock over a route or owner callback.
    pub(super) fn take(&self, revision: u64, current: impl FnOnce() -> bool) -> Result<T, MobileError> {
        let sealed = {
            let mut state = self.0.lock().map_err(|_| unavailable())?;
            if !matches!(*state, State::Sealed(..)) {
                *state = State::Retired;
                return Err(unavailable());
            }
            std::mem::replace(&mut *state, State::Checking)
        };
        let State::Sealed(expected, value) = sealed else { return Err(unavailable()) };
        let valid = expected == revision && current();
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        let active = matches!(std::mem::replace(&mut *state, State::Retired), State::Checking);
        if valid && active { Ok(value) } else { Err(unavailable()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn result_revision_is_unique_one_shot_and_permit_bound() {
        let a = RenderGate::new();
        let b = RenderGate::new();
        let first = a.seal(1).unwrap();
        let second = b.seal(2).unwrap();
        assert_ne!(first, 0);
        assert_ne!(first, second);
        assert!(a.seal(3).is_err());
        assert!(a.take(second, || panic!("foreign revision")).is_err());
        assert!(a.take(first, || true).is_err());
        assert_eq!(b.take(second, || true).unwrap(), 2);
        assert!(b.take(second, || true).is_err());
    }
    #[test]
    fn stale_cancelled_and_premature_results_stay_closed() {
        let stale = RenderGate::new();
        let revision = stale.seal(()).unwrap();
        assert!(stale.take(revision, || false).is_err());
        assert!(stale.take(revision, || true).is_err());
        let cancelled = RenderGate::new();
        let revision = cancelled.seal(()).unwrap();
        cancelled.retire();
        assert!(cancelled.take(revision, || true).is_err());
        let racing = RenderGate::new();
        let revision = racing.seal(()).unwrap();
        assert!(racing.take(revision, || { racing.retire(); true }).is_err());
        let early = RenderGate::new();
        assert!(early.take(0, || true).is_err());
        assert!(early.seal(()).is_err());
    }
}
