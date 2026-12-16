//! Non-wire delivery authority for already prepared private replies.

use std::task::Poll;

use harw_protocol::PortError;

type Release =
    dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<Poll<()>, PortError> + Send + Sync;

/// Holds the exact private response authority around one synchronous socket
/// write poll. The callback must release all its guards before returning.
pub struct PrivateResponseGuard(Box<Release>);

impl PrivateResponseGuard {
    #[must_use]
    pub fn new(
        release: impl Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::new_polling(move |transmit| release(transmit).map(Poll::Ready))
    }

    /// A busy authority may defer this poll only if it never entered the
    /// socket callback. Errors always retire this delivery, including Busy.
    #[must_use]
    pub fn new_polling(
        release: impl Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<Poll<()>, PortError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Box::new(release))
    }

    /// None means the authority was busy. Some(Pending) means the socket
    /// registered its own waker. Neither keeps a lock across the wait.
    pub(crate) fn try_poll<T>(
        &self,
        effect: impl FnOnce() -> Poll<T>,
    ) -> Result<Option<Poll<T>>, PortError> {
        let mut effect = Some(effect);
        let mut outcome = None;
        let decision = (self.0)(&mut || {
            let effect = effect.take().ok_or(PortError::Revoked)?;
            outcome = Some(effect());
            Ok(())
        })?;
        match (decision, outcome) {
            (Poll::Pending, None) => Ok(None),
            (Poll::Ready(()), Some(sent)) => Ok(Some(sent)),
            _ => Err(PortError::Revoked),
        }
    }

    #[cfg(test)]
    pub(crate) fn poll<T>(&self, effect: impl FnOnce() -> Poll<T>) -> Result<Poll<T>, PortError> {
        self.try_poll(effect)?.ok_or(PortError::Revoked)
    }
}

/// A typed result and its in-process authorization for this exact delivery.
pub struct PrivateResponse<T> {
    pub value: T,
    pub guard: PrivateResponseGuard,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_a_pre_callback_deferral_is_safe_to_retry() {
        let paused = PrivateResponseGuard::new_polling(|_| Ok(Poll::Pending));
        let mut calls = 0;
        assert!(matches!(
            paused.try_poll(|| Poll::Ready(calls += 1)),
            Ok(None)
        ));
        assert_eq!(calls, 0);
        let invalid = PrivateResponseGuard::new_polling(|write| {
            write()?;
            Ok(Poll::Pending)
        });
        assert!(matches!(
            invalid.try_poll(|| Poll::Ready(calls += 1)),
            Err(PortError::Revoked)
        ));
        assert_eq!(calls, 1);
        let missing = PrivateResponseGuard::new_polling(|_| Ok(Poll::Ready(())));
        assert!(matches!(
            missing.try_poll(|| Poll::Ready(calls += 1)),
            Err(PortError::Revoked)
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn pending_releases_the_held_authority_and_a_later_denial_never_polls() {
        let authority = Arc::new(Mutex::new(true));
        let current = authority.clone();
        let guard = PrivateResponseGuard::new(move |write| {
            let live = current.try_lock().map_err(|_| PortError::Revoked)?;
            if *live {
                write()
            } else {
                Err(PortError::Revoked)
            }
        });
        let mut polls = 0;
        assert!(matches!(
            guard.poll(|| {
                assert!(authority.try_lock().is_err());
                polls += 1;
                Poll::<()>::Pending
            }),
            Ok(Poll::Pending)
        ));
        assert_eq!(polls, 1);
        {
            let mut live = authority.try_lock().expect("authority released on Pending");
            *live = false;
        }
        assert!(matches!(
            guard.poll(|| {
                polls += 1;
                Poll::Ready(())
            }),
            Err(PortError::Revoked)
        ));
        assert_eq!(polls, 1);
    }
}
