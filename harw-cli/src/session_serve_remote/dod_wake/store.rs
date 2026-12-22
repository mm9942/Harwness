//! One operator-provisioned registration slot for one exact Owner grant.
//! A new grant starts unregistered, even if it points at the same device.
//! The durable event claim deliberately prefers a missed hint over a replay.

mod disk;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::path::Path;

use harw_protocol::{
    PortError,
    dod::{MAX_WAKE_TTL_SECS, WakeReply, WakeRequest},
};
use harw_session_host::dod_read::DodWakeCommit;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

const MIN_INTERVAL_SECS: i64 = 30;
const EVENT_WINDOW: usize = 256;

fn unavailable() -> PortError {
    PortError::Busy("DoD wake storage unavailable".into())
}

fn changed() -> PortError {
    PortError::Denied("DoD wake registration changed".into())
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

// Only for local housekeeping, never for a client request or relay effect.
fn local(action: &mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> {
    action()
}

// A gate must actually run the action. Never turn a skipped callback into
// a successful inspection, registration, claim or handoff.
fn gated(
    authorize: &mut DodWakeCommit<'_>,
    action: impl FnOnce() -> Result<(), PortError>,
) -> Result<(), PortError> {
    let mut action = Some(action);
    let mut done = false;
    authorize(&mut || {
        action.take().ok_or(PortError::Revoked)?()?;
        done = true;
        Ok(())
    })?;
    done.then_some(()).ok_or(PortError::Revoked)
}

// Guard the incoming bearer on malformed, unauthorized and stale requests too.
struct Incoming(WakeRequest);

impl Drop for Incoming {
    fn drop(&mut self) {
        if let WakeRequest::Register { token, .. } = &mut self.0 {
            token.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Token(String);

impl Drop for Token {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    token: Token,
    expires_unix: i64,
}

impl Registration {
    fn live(&self, at: i64) -> bool {
        self.expires_unix > at && self.expires_unix <= at.saturating_add(MAX_WAKE_TTL_SECS)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    authority: ContentDigest,
    revision: u64,
    registration: Option<Registration>,
    last_event: Option<ContentDigest>,
    last_attempt: Option<i64>,
    previous: VecDeque<ContentDigest>,
}

impl State {
    fn empty(authority: ContentDigest, revision: u64) -> Self {
        Self {
            authority,
            revision,
            registration: None,
            last_event: None,
            last_attempt: None,
            previous: VecDeque::new(),
        }
    }

    fn next_revision(&self) -> Result<u64, PortError> {
        self.revision.checked_add(1).ok_or_else(unavailable)
    }

    fn inspect(&self) -> WakeReply {
        WakeReply {
            authority: self.authority.to_string(),
            revision: self.revision,
            expires_unix: self.registration.as_ref().map(|r| r.expires_unix),
        }
    }

    fn revoke(&mut self) -> Result<(), PortError> {
        self.revision = self.next_revision()?;
        self.registration = None;
        Ok(())
    }

    fn expire(&mut self, at: i64) -> Result<bool, PortError> {
        if self.registration.as_ref().is_some_and(|r| !r.live(at)) {
            self.revoke()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn claim(&mut self, event: ContentDigest, at: i64) -> bool {
        if self.last_event == Some(event)
            || self.previous.contains(&event)
            || self
                .last_attempt
                .is_some_and(|last| at < last.saturating_add(MIN_INTERVAL_SECS))
        {
            return false;
        }
        if let Some(last) = self.last_event.replace(event) {
            self.previous.push_front(last);
            self.previous.truncate(EVENT_WINDOW - 1);
        }
        self.last_attempt = Some(at);
        true
    }
}

pub(super) struct Store {
    disk: disk::Disk,
    binding: ContentDigest,
}

impl Store {
    pub(super) fn open(root: &Path, binding: ContentDigest) -> Result<Self, PortError> {
        let disk = disk::Disk::open(root)?;
        {
            let mut slot = disk.lock(Some(binding))?;
            if slot.state.authority != binding {
                slot.state = State::empty(binding, slot.state.next_revision()?);
                slot.publish(&mut local)?;
            } else if slot.initial() || slot.state.expire(now())? {
                slot.publish(&mut local)?;
            }
        }
        Ok(Self { disk, binding })
    }

    fn lock(&self) -> Result<disk::Slot<'_>, PortError> {
        let slot = self.disk.lock(None)?;
        if slot.state.authority != self.binding {
            return Err(PortError::Revoked);
        }
        Ok(slot)
    }

    pub(super) fn apply(
        &self,
        request: WakeRequest,
        authorize: &mut DodWakeCommit<'_>,
    ) -> Result<WakeReply, PortError> {
        let mut query = Incoming(request);
        query.0.validate()?;
        let mut slot = self.lock()?;
        let at = now();
        if slot.state.expire(at)? {
            // A write observed before expiry cannot resurrect that lease.
            // Its unverified expectation cannot authorize any mutation.
            // Inspection and the periodic local sweep persist the tombstone.
            if !matches!(&query.0, WakeRequest::Inspect) {
                return Err(changed());
            }
            slot.publish(authorize)?;
            return Ok(slot.state.inspect());
        }
        let mut reply = slot.state.inspect();
        if matches!(&query.0, WakeRequest::Inspect) {
            gated(authorize, || {
                slot.current()?;
                reply.validate_for(&query.0)
            })?;
            return Ok(reply);
        }
        if !query.0.matches_inspection(&reply) {
            return Err(changed());
        }
        reply.revision = slot.state.next_revision()?;
        // Token rotation does not extend the user's original consent.
        reply.expires_unix = if matches!(&query.0, WakeRequest::Register { .. }) {
            Some(
                reply
                    .expires_unix
                    .unwrap_or(at.saturating_add(MAX_WAKE_TTL_SECS)),
            )
        } else {
            None
        };
        reply.validate_for(&query.0)?;
        slot.state.revision = reply.revision;
        slot.state.registration = match (&mut query.0, reply.expires_unix) {
            (WakeRequest::Register { token, .. }, Some(expires_unix)) => Some(Registration {
                token: Token(std::mem::take(token)),
                expires_unix,
            }),
            (WakeRequest::Withdraw { .. }, None) => None,
            _ => return Err(changed()),
        };
        slot.publish(authorize)?;
        Ok(reply)
    }

    /// Sample before collecting changes. A different revision requires a
    /// new baseline, including after a withdrawal or a token rotation.
    pub(super) fn revision(&self) -> Result<Option<u64>, PortError> {
        let mut slot = self.lock()?;
        if slot.state.expire(now())? {
            slot.publish(&mut local)?;
        }
        Ok(slot
            .state
            .registration
            .as_ref()
            .map(|_| slot.state.revision))
    }

    /// Only a definitive rejection of this exact token may invalidate it.
    /// An older relay response cannot remove a newer registration.
    pub(super) fn invalidate(&self, revision: u64) -> Result<(), PortError> {
        let mut slot = self.lock()?;
        if slot.state.revision == revision && slot.state.registration.is_some() {
            slot.state.revoke()?;
            slot.publish(&mut local)?;
        }
        Ok(())
    }

    /// The caller prepares the local relay before entering here. `send`
    /// performs just one nonblocking local handoff under live authority.
    /// Keep the exclusive slot lock across both gates, including the parent
    /// sync between them. A failed or ambiguous handoff consumes the claim.
    pub(super) fn dispatch(
        &self,
        revision: u64,
        event: Option<ContentDigest>,
        authorize: &mut DodWakeCommit<'_>,
        send: impl FnOnce(&str, i64) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let mut slot = self.lock()?;
        let at = now();
        if slot.state.expire(at)? {
            return slot.publish(&mut local);
        }
        let Some(event) = event else { return Ok(()) };
        if slot.state.revision != revision
            || slot.state.registration.is_none()
            || !slot.state.claim(event, at)
        {
            return Ok(());
        }
        slot.publish(authorize)?;
        gated(authorize, || {
            slot.current()?;
            let registration = slot.state.registration.as_ref().ok_or_else(changed)?;
            if slot.state.revision != revision || !registration.live(now()) {
                return Err(changed());
            }
            send(&registration.token.0, registration.expires_unix)
        })
    }
}
