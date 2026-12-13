//! Non-wire delivery authority for already prepared private replies.

use std::task::Poll;

use harw_protocol::PortError;

type Release =
    dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + Send + Sync;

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
        Self(Box::new(release))
    }

    /// Do not start or resume this write unless the authority admits it.
    /// No lock or authority guard survives a Pending result.
    pub(crate) fn poll<T>(&self, effect: impl FnOnce() -> Poll<T>) -> Result<Poll<T>, PortError> {
        let mut effect = Some(effect);
        let mut outcome = None;
        (self.0)(&mut || {
            let effect = effect.take().ok_or(PortError::Revoked)?;
            outcome = Some(effect());
            Ok(())
        })?;
        outcome.ok_or(PortError::Revoked)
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
