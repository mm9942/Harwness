//! Device-local owner operations. With an installed assistant only its
//! identity, membership, peer pin and catalog are consulted, and no AuthHub,
//! cloud or model client is constructed. A device without any installed one
//! proves itself in `device`, which asks its own AuthHub and no other host.
//! Local data and keys live outside transferable profile roots.

mod device;
pub(crate) mod service;

pub(super) use device::DeviceOwner;

use std::os::unix::fs::MetadataExt as _;

use harw_protocol::uia::AssistantInstanceId;
use harw_session_host::{
    uia_catalog::PersonalUiaCatalog, uia_grants::AssistantMembershipGate as _,
};
use harw_types::PermissionTier;

use crate::{
    admin::membership::Registry,
    personal_uia_grant::active_device,
    personal_uia_provision::{STORE, lock_current_remote, open_private},
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

use super::super::storage::{open_private_child, same_identity};
use super::*;

pub(super) fn run(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    args: &SpaceArgs,
    body: Option<&str>,
) -> Result<Value, String> {
    if args.mode == Mode::Hosted || args.action.discloses() {
        return Err(unavailable().to_string());
    }
    if let Action::Ask(query) = &args.action {
        return inference::run(
            home,
            device,
            requested,
            args,
            query,
            body.ok_or("Frage fehlt.")?,
        );
    }
    with_live(
        home,
        device,
        requested,
        args.mode,
        &args.action,
        |context, namespace, confirmation, check| {
            execute(context, namespace, args, body, confirmation, check)
        },
    )
}

pub(super) fn with_live<T>(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    mode: Mode,
    action: &Action,
    run: impl FnOnce(
        &Context<'_>,
        &Namespace,
        ContentDigest,
        &dyn Fn() -> Result<(), HostError>,
    ) -> Result<T, HostError>,
) -> Result<T, String> {
    if mode == Mode::Hosted || action.discloses() {
        return Err(unavailable().to_string());
    }
    let instance = requested
        .map(AssistantInstanceId::parse)
        .transpose()
        .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
    let profile = harw_home::active_profile_name(home);
    let path = harw_home::profile_dir(home, &profile)
        .map_err(|_| STORAGE_ERROR)?
        .join(STATE_DIR_NAME)
        .join("remote");
    let remote = open_private(&path).map_err(|_| STORAGE_ERROR)?;
    // Only an index that lists nothing leads to the memory of this device. An
    // unreadable one, or a listed assistant that is paused, revoked or
    // damaged, never does.
    if load_profile(&remote)
        .map_err(|err| err.to_string())?
        .entries()
        .next()
        .is_none()
    {
        let place = device::Place {
            home,
            profile: &profile,
            path: &path,
            remote: &remote,
        };
        return device::with_live(&place, device, requested, mode, action, run);
    }
    let mut run = Some(run);
    let registry = Registry::open(path.clone())?;
    let member = registry.owner_provisioning_membership(device)?;
    let _policy = lock_current_remote(&path, &remote)?;
    let mut result = None;
    registry
        .with_current_member(&member, &mut || {
            if active_device(&path, &member)?.tier != PermissionTier::Owner {
                return Err(HostError::Revoked);
            }
            let index = load_profile(&remote)?;
            let owner = index
                .entries()
                .next()
                .map(|(key, _)| &key.scope)
                .ok_or_else(unavailable)?;
            if owner.tenant != member.tenant || owner.user_id != member.user_id {
                return Err(unavailable());
            }
            let (key, slot) = index.select(owner, instance.as_ref())?;
            let root = open_private_child(&remote, STORE)?;
            let installed = slot.open_root(&root, key)?;
            let catalog =
                PersonalUiaCatalog::from_directory(open_private_child(&root, "catalog")?)?;
            let record = catalog.read(key)?.ok_or_else(unavailable)?;
            if record.coordinator_node != key.scope.issuer
                || record.coordinator_key != key.scope.issuer_key_fingerprint
            {
                return Err(unavailable());
            }
            catalog.with_exact_records(&[&record], || {
                require_host(home, &record, action)?;
                let home_directory = open_private(home)?;
                let mut namespace = Namespace::new(&record, &member, mode)?;
                namespace.id = digest(&("uia-local-memory/v1", &profile, namespace.id))?;
                let context = Context {
                    home,
                    instance: &home_directory,
                    owner: MemoryOwner::Installed {
                        catalog: &record,
                        member: &member,
                    },
                    identity: Identity::from_member(&member),
                    send: None,
                    device_grant: None,
                    processor: None,
                    source_epoch: None,
                    now: Timestamp::now(),
                };
                let meta = installed.metadata()?;
                let confirmation = digest(&(
                    "uia-local-review/v1",
                    &profile,
                    meta.dev(),
                    meta.ino(),
                    &record,
                ))?;
                let operation = run.take().ok_or_else(unavailable)?;
                result = Some(operation(&context, &namespace, confirmation, &|| {
                    require_host(home, &record, action)?;
                    if harw_home::active_profile_name(home) != profile
                        || !same_identity(&open_private(home)?, &home_directory)?
                        || !same_identity(&open_private(&path)?, &remote)?
                        || !same_identity(
                            &slot.open_root(&open_private_child(&remote, STORE)?, key)?,
                            &installed,
                        )?
                    {
                        return Err(HostError::Revoked);
                    }
                    Ok(())
                })?);
                Ok(())
            })
        })
        .map_err(|err| err.to_string())?;
    result.ok_or_else(|| unavailable().to_string())
}
