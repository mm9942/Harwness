//! DoD calls on the exact connection for the selected profile.

use super::{MobileCore, MobileError, PortFuture, SessionPort};

impl MobileCore {
    pub(crate) fn with_dod_port<T, F>(&self, call: F) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort, &'a [String]) -> PortFuture<'a, T>
            + Send
            + 'static,
    {
        let state = self.shared.state();
        let link = state.active()?;
        #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
        if link.backend.kind() == super::BackendKind::Remote
            && let Some(profile) = state.profile.clone()
            && let Some(role) = self.shared.dialer.managed_for(&profile, &self.local)
        {
            let profile_epoch = state.profile_epoch;
            drop(state);
            return self.with_managed_dod_port(link, profile, profile_epoch, role, call);
        }
        drop(state);
        self.run(async move {
            link.request_with_revocation_policy(
                super::REQUEST_TIMEOUT,
                call(link.backend.port(), link.backend.features()),
                false,
            )
            .await
        })
    }

    #[cfg(all(unix, feature = "android-vpn", feature = "onion"))]
    fn with_managed_dod_port<T, F>(
        &self,
        link: std::sync::Arc<super::Link>,
        profile: super::ValidatedProfile,
        profile_epoch: u64,
        role: std::sync::Arc<super::route::managed::ProfileRollover>,
        call: F,
    ) -> Result<T, MobileError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a dyn SessionPort, &'a [String]) -> PortFuture<'a, T>
            + Send
            + 'static,
    {
        use harw_protocol::{
            channel::ClientChannel,
            session_wire::{ClientCaps, features},
        };
        use harw_session_remote::{ConnectFailureKind, ConnectOptions, RemotePort, rollover::RolloverError};
        use std::time::Duration;
        use tokio::time::{Instant, timeout};

        let shared = self.shared.clone();
        self.run(async move {
            if !shared.state().same_link(&link) {
                return Err(MobileError::Disconnected);
            }
            let lifetime = shared.dialer.bind_managed(&profile, &role).map_err(|error| {
                MobileError::Connect { detail: error.to_string() }
            })?;
            let mut options = ConnectOptions::new("Harw DoD");
            options.limits.hello_timeout = super::route::ONION_HELLO_TIMEOUT;
            options.requested_caps = Some(ClientCaps { observe: true, ..ClientCaps::NONE });
            options.features = [
                features::DOD_READ_V1,
                features::DOD_VERDICTS_V1,
                features::DOD_FEED_V1,
                features::DOD_INBOX_V1,
                features::DOD_ANSWER_V1,
                features::DOD_ANSWER_RECEIPT_V1,
            ].map(str::to_owned).to_vec();
            let cancellation = link.stop.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            // The durable route and independent checkpoint are checked on both
            // sides of acquisition. DoD reuses only its own channel cache entry.
            let purpose = profile_epoch.to_be_bytes();
            let deadline = Instant::now() + Duration::from_secs(240);
            let request = async {
                let connection = role.owner.acquire_channel(
                    ClientChannel::Dod, &purpose, options, deadline, &cancellation,
                ).await.map_err(|error| match &error {
                    RolloverError::Connect(failure) if matches!(
                        failure.kind(),
                        ConnectFailureKind::AuthorityDenied | ConnectFailureKind::UnsupportedRoute
                    ) => MobileError::Denied { detail: "DoD was not granted on this route".into() },
                    _ => MobileError::Connect { detail: error.to_string() },
                })?;
                if connection.route_retired()
                    || connection.hello_ack().host_epoch != link.backend.host_epoch()
                    || !shared.state().same_link(&link)
                {
                    return Err(MobileError::Disconnected);
                }
                let port = RemotePort::from_shared(connection);
                let negotiated = &port.connection().hello_ack().features;
                let result = timeout(super::REQUEST_TIMEOUT, call(&port, negotiated))
                    .await
                    .map_err(|_| MobileError::Transport {
                        detail: "DoD did not answer in time".into(),
                    })?;
                if port.connection().route_retired() || !shared.state().same_link(&link) {
                    return Err(MobileError::Disconnected);
                }
                result.map_err(MobileError::from)
            };
            tokio::select! {
                biased;
                () = lifetime.retired() => Err(MobileError::Disconnected),
                () = link.stop.cancelled() => Err(MobileError::Disconnected),
                result = request => result,
            }
        })
    }
}
