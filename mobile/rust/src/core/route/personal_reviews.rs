//! Typed one-request personal assistant channels. These have the same route
//! ownership rules, but never share grants, handshakes or message types.
use super::{
    ConnectCancellation, ConnectFailure, Dialer, LocalNode, OptionalOnionRoute, ValidatedProfile,
    assistant_target, onion_transport_options, route_retired,
};

macro_rules! reviewed_dial {
    ($method:ident, $over:ident, $connection:ident) => {
        pub(in crate::core) async fn $method(
            &self,
            route: &OptionalOnionRoute,
            profile: &ValidatedProfile,
            local: &LocalNode,
            managed_rollover: bool,
            deadline: tokio::time::Instant,
            cancellation: &ConnectCancellation,
        ) -> Result<harw_session_remote::$connection, ConnectFailure> {
            // Use the active visit's transport. Never bind a new network or
            // fall back to the original locator on a managed enrollment.
            #[cfg(all(unix, feature = "android-vpn"))]
            if let Some(managed) = self.managed_for(profile, local) {
                if !managed_rollover {
                    return Err(route_retired());
                }
                return super::managed::on_bound_route(
                    &route.lifetime,
                    cancellation,
                    deadline,
                    managed.owner.$method(deadline, cancellation),
                )
                .await;
            }
            if managed_rollover {
                return Err(route_retired());
            }
            let _ = deadline;
            let target = assistant_target(profile)?;
            let stream = self
                .dial_assistant(route, target.locator, cancellation)
                .await?;
            harw_session_remote::$over(
                stream,
                target,
                local,
                &profile.verifier,
                &onion_transport_options(),
                cancellation,
                route.lifetime.clone(),
            )
            .await
        }
    };
}

impl Dialer {
    reviewed_dial!(
        connect_assistant_inbox,
        connect_assistant_inbox_over,
        AssistantInboxConnection
    );
    reviewed_dial!(
        connect_assistant_permissions,
        connect_assistant_permissions_over,
        AssistantPermissionsConnection
    );
    reviewed_dial!(
        connect_assistant_lifecycle,
        connect_assistant_lifecycle_over,
        AssistantLifecycleConnection
    );
    reviewed_dial!(
        connect_assistant_settings,
        connect_assistant_settings_over,
        AssistantSettingsConnection
    );
    reviewed_dial!(
        connect_assistant_workbench,
        connect_assistant_workbench_over,
        AssistantWorkbenchConnection
    );
    reviewed_dial!(
        connect_assistant_setup,
        connect_assistant_setup_over,
        AssistantSetupConnection
    );
}
