//! Local read-only setup. Do not copy membership identifiers to other hosts.

use super::{EXIT_OK, EXIT_REFUSED, GlobalArgs, Outcome, json};
use harw_protocol::dod::OverviewScope;
use harw_types::{DeviceId, PermissionTier};

pub(super) fn run(global: &GlobalArgs, device: &str) -> Outcome {
    let identity = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(resolve(global, device)));
    let Some(binding) = identity else {
        return Outcome::new(
            EXIT_REFUSED,
            "DoD · Die lokale Owner-Mitgliedschaft und der aktuelle Onion-Schlüssel sind nicht bestätigt.",
            json!({"state":"unavailable"}),
        );
    };
    Outcome::new(
        EXIT_OK,
        format!("Gerätebindung für die Übersicht · {binding}"),
        json!({"state":"available","binding":binding}),
    )
}

async fn resolve(global: &GlobalArgs, device: &str) -> Option<String> {
    let home = crate::home::resolve_home(global.home.clone()).ok()?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_ref()
        .is_some_and(|expected| expected != &profile)
    {
        return None;
    }
    let directory = harw_home::profile_dir(&home, &profile).ok()?;
    let remote = directory
        .join(crate::session_serve::STATE_DIR_NAME)
        .join("remote");
    let config = harw_config::discover_config(&[home.clone(), directory]).ok()?;
    let (node, pin) = crate::personal_uia_provision::local_coordinator(&config)
        .await
        .ok()?;
    let registry = crate::admin::membership::Registry::open(remote.clone()).ok()?;
    let device = DeviceId::try_from_str(device).ok()?;
    let member = registry.owner_provisioning_membership(&device).ok()?;
    if crate::personal_uia_grant::active_device(&remote, &member)
        .ok()?
        .tier
        != PermissionTier::Owner
        || registry.owner_provisioning_membership(&device).ok()? != member
        || harw_home::active_profile_name(&home) != profile
    {
        return None;
    }
    Some(
        OverviewScope::from_membership(
            (node.as_str(), &pin),
            (member.tenant.as_str(), &member.user_id),
            (
                member.device.as_str(),
                member.node.as_str(),
                &member.key_fingerprint,
            ),
            member.issued_revision,
        )?
        .reference(),
    )
}
