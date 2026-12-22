//! Device-bound, explicitly requested DoD wake registration.

use harw_protocol::{
    ClientCaps, SessionPort,
    channel::ClientChannel,
    dod::{WakeReply, WakeRequest},
    methods::METHOD_DOD_WAKE,
    session_wire::features,
};
use harw_session_remote::{ConnectOptions, GuardedWakeRequest, RemotePort};
use harw_types::SessionId;
use std::{future::Future, sync::Arc, time::Duration};

use super::{CONNECT_TIMEOUT, Carrier, DodClient, DodError, DodSourceIdentity, rollover_failure};

#[cfg(test)]
mod tests;

/// One inspected or committed registration on a managed DoD source. The
/// private source and host epoch keep stale observations out of later visits.
/// The device token is write-only.
#[derive(Clone)]
pub struct DodWakeState {
    visit: DodSourceIdentity,
    host_epoch: u64,
    reply: WakeReply,
}

impl DodWakeState {
    /// Opaque consent scope. A changed authority requires fresh opt-in.
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.reply.authority
    }

    /// Current compare-and-swap revision, including after a withdrawal.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.reply.revision
    }

    /// Host expiry in Unix seconds, or `None` if no registration is active.
    #[must_use]
    pub fn expires_unix(&self) -> Option<i64> {
        self.reply.expires_unix
    }
}

fn options() -> ConnectOptions {
    let mut options = ConnectOptions::new("DoD wake");
    options.requested_caps = Some(ClientCaps::OBSERVE);
    options.features = vec![features::DOD_WAKE_V1.into()];
    options
}

impl DodClient {
    /// Inspect the device's current grant and registration without registering.
    /// This operation requires a managed, pinned Onion enrollment.
    ///
    /// # Errors
    /// Fails for a retired client, unsupported carrier or missing grant.
    pub async fn wake_inspect(&self) -> Result<DodWakeState, DodError> {
        self.wake(GuardedWakeRequest::new(WakeRequest::Inspect), None)
            .await
    }

    /// Register or rotate a token after explicit consent for the inspected
    /// authority. The caller must recheck consent on each rotation.
    ///
    /// # Errors
    /// Fails if the visit, authority or revision changed. After an uncertain
    /// write, inspect again before deciding whether to make a new change.
    pub fn wake_register<'a>(
        &'a self,
        expected: &'a DodWakeState,
        token: String,
    ) -> impl Future<Output = Result<DodWakeState, DodError>> + Send + 'a {
        // Wrap synchronously so even dropping an unpolled future erases the token.
        let request = GuardedWakeRequest::new(WakeRequest::Register {
            expected_authority: expected.authority().to_owned(),
            expected_revision: expected.revision(),
            token,
        });
        self.wake(request, Some(expected))
    }

    /// Withdraw only the exact registration previously observed by this client.
    ///
    /// # Errors
    /// Fails on stale scope, revision or revoked access. Inspect again after
    /// an uncertain write. No change is automatically replayed.
    pub async fn wake_withdraw(&self, expected: &DodWakeState) -> Result<DodWakeState, DodError> {
        let request = GuardedWakeRequest::new(WakeRequest::Withdraw {
            expected_authority: expected.authority().to_owned(),
            expected_revision: expected.revision(),
        });
        self.wake(request, Some(expected)).await
    }

    async fn wake(
        &self,
        request: GuardedWakeRequest,
        expected: Option<&DodWakeState>,
    ) -> Result<DodWakeState, DodError> {
        request.query().validate().map_err(|_| DodError::Invalid)?;
        if self.stop.is_cancelled() {
            return Err(DodError::Retired);
        }
        if expected.is_some_and(|seen| {
            seen.visit != self.visit || seen.reply.validate_for(&WakeRequest::Inspect).is_err()
        }) {
            return Err(DodError::Stale);
        }
        let Carrier::Managed(owner) = &self.carrier else {
            return Err(DodError::Denied);
        };
        if !owner.matches_profile(&self.profile.0) {
            return Err(DodError::Stale);
        }
        let _active = self.wake_active.try_lock().map_err(|_| DodError::Busy)?;
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        let purpose = SessionId::new();
        let cancellation = self.stop.child_token();
        let _stop = cancellation.clone().drop_guard();
        let mut lease = None;
        let acquire = async {
            owner
                .synchronize_channel_before(deadline, &cancellation)
                .await?;
            owner
                .acquire_visit(
                    ClientChannel::Dod,
                    purpose.as_str().as_bytes(),
                    options(),
                    deadline,
                    &cancellation,
                    &mut lease,
                )
                .await
        };
        let connection = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(DodError::Retired),
            result = tokio::time::timeout_at(deadline, acquire) => {
                result.map_err(|_| DodError::Unavailable)?.map_err(rollover_failure)?
            }
        };
        let _lease = lease.ok_or(DodError::Retired)?;
        let hello = connection.hello_ack();
        if connection.authenticated_node() != Some(self.profile.0.node_id())
            || !ClientChannel::Dod.negotiated_domain_method(METHOD_DOD_WAKE, hello)
        {
            return Err(DodError::Denied);
        }
        let host_epoch = hello.host_epoch;
        if expected.is_some_and(|seen| seen.host_epoch != host_epoch) {
            return Err(DodError::Stale);
        }
        let port = RemotePort::from_rollover(connection, Arc::clone(owner));
        let current = || {
            if port.connection().peer_revoked() {
                Err(DodError::PeerRevoked)
            } else if self.stop.is_cancelled()
                || port
                    .connection()
                    .check_session_link(Duration::from_secs(60))
                    .is_err()
            {
                Err(DodError::Retired)
            } else {
                Ok(())
            }
        };
        let reply = exchange(
            request,
            expected.map(|seen| &seen.reply),
            current,
            |query| self.rpc(&port, port.dod_wake(query)),
        )
        .await?;
        Ok(DodWakeState {
            visit: self.visit.clone(),
            host_epoch,
            reply,
        })
    }
}

// Each operation opens its own leased socket. Keep the token local until
// Inspect on that same socket confirms the caller's authority and revision.
async fn exchange<F>(
    request: GuardedWakeRequest,
    expected: Option<&WakeReply>,
    current: impl Fn() -> Result<(), DodError>,
    mut call: impl FnMut(WakeRequest) -> F,
) -> Result<WakeReply, DodError>
where
    F: Future<Output = Result<WakeReply, DodError>>,
{
    current()?;
    let inspected = call(WakeRequest::Inspect).await?;
    current()?;
    inspected
        .validate_for(&WakeRequest::Inspect)
        .map_err(|_| DodError::Invalid)?;
    if matches!(request.query(), WakeRequest::Inspect) {
        return Ok(inspected);
    }
    if expected != Some(&inspected) || !request.query().matches_inspection(&inspected) {
        return Err(DodError::Stale);
    }
    current()?;
    // The remote port validates the reply against its guarded original before
    // releasing the bearer. This layer never clones the token for comparison.
    let registering = matches!(request.query(), WakeRequest::Register { .. });
    let result = call(request.into_inner()).await;
    match (current(), result) {
        (Ok(()), Ok(reply)) if reply.validate_change_after(&inspected, registering).is_ok() => {
            Ok(reply)
        }
        (Ok(()), Err(error @ (DodError::Denied | DodError::Busy))) => Err(error),
        (Err(DodError::PeerRevoked), _) | (_, Err(DodError::PeerRevoked)) => {
            Err(DodError::PeerRevoked)
        }
        _ => Err(DodError::WakeOutcomeUnknown),
    }
}
