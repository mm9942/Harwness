//! One operator-provisioned registration slot for one exact Owner grant.
//! A new grant starts unregistered, even if it points at the same device. Only
//! a standing consent of the same enrollment outlives a restart of the gateway.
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
        if let WakeRequest::Register { token, .. } | WakeRequest::RegisterStanding { token, .. } =
            &mut self.0
        {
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
    /// Absent only after Google rejected the token of a standing consent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<Token>,
    expires_unix: i64,
    /// The enrollment of a consent without an end. Absent: ends at `expires_unix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    standing: Option<ContentDigest>,
}

impl Registration {
    fn live(&self, at: i64) -> bool {
        self.expires_unix > at && self.expires_unix <= at.saturating_add(MAX_WAKE_TTL_SECS)
    }

    /// Time ends only a consent with an end. A standing one is merely not
    /// `live` until its next renewal.
    fn ended(&self, at: i64) -> bool {
        self.standing.is_none() && !self.live(at)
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
        if self.registration.as_ref().is_some_and(|r| r.ended(at)) {
            self.revoke()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Extend the lease of a standing consent well before its end, or repair
    /// one that a changed clock left behind. The caller publishes the result
    /// under live Owner authority. The revision stays.
    fn renew(&mut self, at: i64) -> bool {
        let end = at.saturating_add(MAX_WAKE_TTL_SECS);
        match &mut self.registration {
            Some(r)
                if r.standing.is_some()
                    && (r.expires_unix <= at.saturating_add(MAX_WAKE_TTL_SECS / 2)
                        || r.expires_unix > end) =>
            {
                r.expires_unix = end;
                true
            }
            _ => false,
        }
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

/// The active registration as the delivery loop sees it.
pub(super) struct Current {
    pub revision: u64,
    pub standing: bool,
    /// False while the phone still has to register a new token.
    pub deliverable: bool,
}

pub(super) struct Store {
    disk: disk::Disk,
    binding: ContentDigest,
    consent: ContentDigest,
}

impl Store {
    /// `binding` fences every visit of this start. `consent` names only the
    /// enrollment, so that a standing consent of the same one is taken over.
    pub(super) fn open(
        root: &Path,
        binding: ContentDigest,
        consent: ContentDigest,
    ) -> Result<Self, PortError> {
        let disk = disk::Disk::open(root)?;
        {
            let mut slot = disk.lock(Some(binding))?;
            if slot.state.authority != binding {
                let mut next = State::empty(binding, slot.state.next_revision()?);
                let old = &mut slot.state;
                if old
                    .registration
                    .as_ref()
                    .is_some_and(|r| r.standing == Some(consent))
                {
                    // The lease keeps its end, also a past one. The claims stay
                    // as well, so that no event is replayed.
                    next.registration = old.registration.take();
                    next.last_event = old.last_event.take();
                    next.last_attempt = old.last_attempt.take();
                    next.previous = std::mem::take(&mut old.previous);
                }
                slot.state = next;
                slot.publish(&mut local)?;
            } else if slot.initial() || slot.state.expire(now())? {
                slot.publish(&mut local)?;
            }
        }
        Ok(Self {
            disk,
            binding,
            consent,
        })
    }

    /// End a stored registration without a mount, after its device has
    /// definitely lost the Owner role.
    pub(super) fn forget(root: &Path) -> Result<(), PortError> {
        let disk = disk::Disk::open(root)?;
        let mut slot = disk.lock(None)?;
        if slot.state.registration.is_some() {
            slot.state.revoke()?;
            slot.publish(&mut local)?;
        }
        Ok(())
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
            if !query.0.is_inspection() {
                return Err(changed());
            }
            slot.publish(authorize)?;
            return Ok(slot.state.inspect());
        }
        // A write must meet exactly the lease that the client has inspected.
        // Only an inspection renews it, as the one commit of its request.
        if query.0.is_inspection() && slot.state.renew(at) {
            let reply = slot.state.inspect();
            reply.validate_for(&query.0)?;
            slot.publish(authorize)?;
            return Ok(reply);
        }
        let mut reply = slot.state.inspect();
        if query.0.is_inspection() {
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
        // Token rotation does not extend the user's original consent. A new
        // standing consent keeps the current end too, until the host renews it.
        reply.expires_unix = if query.0.registers() {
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
                token: Some(Token(std::mem::take(token))),
                expires_unix,
                standing: None,
            }),
            (WakeRequest::RegisterStanding { token, .. }, Some(expires_unix)) => {
                Some(Registration {
                    token: Some(Token(std::mem::take(token))),
                    expires_unix,
                    standing: Some(self.consent),
                })
            }
            (WakeRequest::Withdraw { .. }, None) => None,
            _ => return Err(changed()),
        };
        slot.publish(authorize)?;
        Ok(reply)
    }

    /// Sample before collecting changes. A different revision requires a
    /// new baseline, including after a withdrawal or a token rotation.
    pub(super) fn current(&self) -> Result<Option<Current>, PortError> {
        let mut slot = self.lock()?;
        if slot.state.expire(now())? {
            slot.publish(&mut local)?;
        }
        Ok(slot.state.registration.as_ref().map(|r| Current {
            revision: slot.state.revision,
            standing: r.standing.is_some(),
            deliverable: r.token.is_some(),
        }))
    }

    #[cfg(test)]
    fn revision(&self) -> Result<Option<u64>, PortError> {
        Ok(self.current()?.map(|slot| slot.revision))
    }

    /// Extend the lease of this standing consent, if it is due. `authorize`
    /// must hold the live Owner authority, because time alone proves nothing.
    pub(super) fn renew(
        &self,
        revision: u64,
        authorize: &mut DodWakeCommit<'_>,
    ) -> Result<(), PortError> {
        let mut slot = self.lock()?;
        if slot.state.revision == revision && slot.state.renew(now()) {
            slot.publish(authorize)?;
        }
        Ok(())
    }

    /// The full end of this exact registration. A late call cannot remove a
    /// newer one.
    pub(super) fn invalidate(&self, revision: u64) -> Result<(), PortError> {
        let mut slot = self.lock()?;
        if slot.state.revision == revision && slot.state.registration.is_some() {
            slot.state.revoke()?;
            slot.publish(&mut local)?;
        }
        Ok(())
    }

    /// Only a definitive rejection of this exact token may remove it. A
    /// standing consent stays and waits for the next token of the phone, which
    /// sees the new revision. A consent with an end is over.
    pub(super) fn reject_token(&self, revision: u64) -> Result<(), PortError> {
        let mut slot = self.lock()?;
        if slot.state.revision != revision {
            return Ok(());
        }
        let next = slot.state.next_revision()?;
        match &mut slot.state.registration {
            None => return Ok(()),
            Some(r) if r.standing.is_some() => r.token = None,
            registration => *registration = None,
        }
        slot.state.revision = next;
        slot.publish(&mut local)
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
        if slot.state.revision != revision {
            return Ok(());
        }
        match &slot.state.registration {
            Some(r) if r.token.is_some() => {
                // A standing lease must be renewed first. Claim nothing until then.
                if !r.live(at) {
                    return Err(changed());
                }
            }
            _ => return Ok(()),
        }
        if !slot.state.claim(event, at) {
            return Ok(());
        }
        slot.publish(authorize)?;
        gated(authorize, || {
            slot.current()?;
            let registration = slot.state.registration.as_ref().ok_or_else(changed)?;
            if slot.state.revision != revision || !registration.live(now()) {
                return Err(changed());
            }
            let token = registration.token.as_ref().ok_or_else(changed)?;
            send(&token.0, registration.expires_unix)
        })
    }
}
