//! Optional existing-device proof and explicit, minimal handoff. This path
//! can neither enroll a device nor enable a notebook or a memory grant.

use std::fs::File;

use harw_types::ContentDigest;

use super::{
    flow::{Change, Evidence, PlanArgs, Review},
    local::Site,
};

#[cfg(all(target_os = "linux", feature = "onion"))]
mod hosted {
    use harw_types::DeviceId;
    use serde_json::json;
    use std::{
        os::unix::fs::{FileTypeExt as _, MetadataExt as _},
        path::Path,
    };

    use super::*;
    use crate::{
        personal_uia_grant::{Target, require_delegate_owner},
        personal_uia_workbench,
        setup_cmd::{
            bootstrap,
            flow::{Goal, exact},
            journal::{Journal, Phase},
            local::{CHANGED, digest},
        },
    };

    const UNAVAILABLE: &str = "Aktive UIA, aktuelle Owner-Mitgliedschaft, Sendefreigabe und Geräteschlüssel lokal prüfen.";

    // The operator sees only an opaque destination fingerprint. Planning
    // inspects local endpoint metadata, never token contents or a live socket.
    fn endpoint_file(path: &Path, socket: bool) -> Result<ContentDigest, String> {
        let parent = path.parent().ok_or(UNAVAILABLE)?;
        let directory = parent.metadata().map_err(|_| UNAVAILABLE)?;
        let meta = path.symlink_metadata().map_err(|_| UNAVAILABLE)?;
        if !path.is_absolute()
            || !directory.is_dir()
            || directory.mode() & 0o022 != 0
            || (socket && !meta.file_type().is_socket())
            || (!socket && (!meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o027 != 0))
        {
            return Err(UNAVAILABLE.into());
        }
        digest(&(
            path.as_os_str().as_encoded_bytes(),
            directory.dev(),
            directory.ino(),
            meta.dev(),
            meta.ino(),
            meta.uid(),
            meta.gid(),
            meta.mode(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))
    }

    fn endpoint(config: &harw_config::ResolvedConfig) -> Result<ContentDigest, String> {
        let section = &config.harness.session_listener;
        let listener = crate::session_listener::plan(section).map_err(|_| UNAVAILABLE)?;
        if !section.enabled || !listener.onion {
            return Err(UNAVAILABLE.into());
        }
        let infra = config.infrastructure.as_ref().ok_or(UNAVAILABLE)?;
        let socket = endpoint_file(infra.auth_socket.as_deref().ok_or(UNAVAILABLE)?, true)?;
        let token = infra
            .token_file
            .as_deref()
            .map(|path| endpoint_file(path, false))
            .transpose()?;
        digest(&(
            "harw.setup.existing-device/v1",
            &listener.node,
            &config.infrastructure,
            socket,
            token,
        ))
    }

    pub(in crate::setup_cmd) fn prepare(
        site: &Site,
        root: &File,
        args: &PlanArgs,
    ) -> Result<Change, String> {
        let config = site.resolve(&site.document(root)?)?;
        resolved(site, root, args, &config)
    }

    fn resolved(
        site: &Site,
        root: &File,
        args: &PlanArgs,
        config: &harw_config::ResolvedConfig,
    ) -> Result<Change, String> {
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        let instance = args.instance.as_deref().ok_or(UNAVAILABLE)?;
        let source = if let Some(id) = args.source_receipt {
            let receipt = Journal::read(site, id)?.ok_or(CHANGED)?;
            if receipt.review.goal != Goal::Bootstrap
                || receipt.phase != Phase::Verified
                || receipt.evidence != Evidence::BootstrapReady
                || receipt.installation != Some(site.installation(root)?)
            {
                return Err(CHANGED.into());
            }
            bootstrap::verified(site, root)?;
            Some((id, receipt.observed))
        } else {
            None
        };
        let revision = site.revision(root, &site.document(root)?)?;
        let endpoint = endpoint(config)?;
        Ok(Change::check(
            digest(&(revision, &device, instance, source, endpoint))?,
            json!({
                "operation":if source.is_some() {"save_setup_note"} else {"verify_existing_device"},
                "instance":instance, "device":device, "owner_proof_after_confirmation":true,
                "local_authhub_public_key_lookup":true, "endpoint_revision":endpoint,
                "sends_local_authhub_credential":config.infrastructure.as_ref().is_some_and(|infra| infra.token_file.is_some()),
                "source_receipt":args.source_receipt,
                "summary":args.source_receipt.map(personal_uia_workbench::setup_summary),
                "shared_with":if source.is_some() {"enrolled_owner_devices_of_exact_notebook"} else {"nobody"},
                "remote_setup_read":if source.is_some() {"handoff_time_only_unless_device_separately_approves_local_health"} else {"none"},
                "memory_promotion":false,"model_access":false,"changes_membership":false,
                "grants_access":false,"requires_existing_notebook":source.is_some(),
            }),
        ))
    }

    async fn target(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<Target, String> {
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        let instance = args.instance.as_deref().ok_or(UNAVAILABLE)?;
        let target =
            Target::open_reviewed(&site.home, &device, Some(instance), |profile, config| {
                if profile != site.profile_name
                    || resolved(site, &site.require_root()?, args, config)?.before != review.before
                {
                    return Err(CHANGED.into());
                }
                exact(site, args, review, deadline)
            })
            .await
            .map_err(|_| UNAVAILABLE)?;
        exact(site, args, review, deadline)?;
        if target.profile_name() != site.profile_name || !target.record().is_active() {
            return Err(CHANGED.into());
        }
        Ok(target)
    }

    fn device_proof(target: &Target) -> Result<ContentDigest, String> {
        target
            .with_current_work_directory_at_live_epoch(|_, _, record, epoch| {
                require_delegate_owner(target.remote_dir(), target.member())?;
                if !record.is_active() {
                    return Err(harw_session_host::HostError::Revoked);
                }
                let member = target.member();
                let grant = target.current_send_grant()?;
                target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
                    digest(&(
                        "harw.setup.device/v1",
                        record,
                        epoch,
                        target.directory_identity()?,
                        &member.device,
                        &member.node,
                        member.key_fingerprint,
                        member.issued_revision,
                        grant.revision,
                        grant.expires_at,
                    ))
                    .map_err(harw_session_host::HostError::Storage)
                })
            })
            .map_err(|_| UNAVAILABLE.into())
    }

    pub(in crate::setup_cmd) async fn proof(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<ContentDigest, String> {
        let target = target(site, args, review, deadline).await?;
        if let Some(source) = args.source_receipt {
            return personal_uia_workbench::setup_handoff(
                &site.home,
                &target,
                source,
                None,
                || true,
            )
            .map_err(|_| "Notizbuch für dieses aktive Owner-Gerät gesondert freigeben.".into());
        }
        device_proof(&target)
    }

    pub(in crate::setup_cmd) async fn apply(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        approved: ContentDigest,
        deadline: i64,
    ) -> Result<Evidence, String> {
        exact(site, args, review, deadline)?;
        let target = target(site, args, review, deadline).await?;
        exact(site, args, review, deadline)?;
        if let Some(source) = args.source_receipt {
            let until = jiff::Timestamp::from_second(deadline).map_err(|_| CHANGED)?;
            personal_uia_workbench::setup_handoff(
                &site.home,
                &target,
                source,
                Some((approved, until)),
                || exact(site, args, review, deadline).is_ok(),
            )
            .map_err(|_| UNAVAILABLE)?;
            Ok(Evidence::SetupNoteSaved)
        } else {
            if device_proof(&target)? != approved {
                return Err(CHANGED.into());
            }
            Ok(Evidence::DeviceAuthorized)
        }
    }

    pub(in crate::setup_cmd) async fn readback(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        approved: ContentDigest,
        deadline: i64,
    ) -> Result<(), String> {
        let source = args.source_receipt.ok_or(CHANGED)?;
        let target = target(site, args, review, deadline).await?;
        let until = jiff::Timestamp::from_second(deadline).map_err(|_| CHANGED)?;
        personal_uia_workbench::verify_setup_handoff(&site.home, &target, source, approved, until)
            .map_err(|_| UNAVAILABLE)?;
        exact(site, args, review, deadline)
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(super) use hosted::{apply, prepare, proof, readback};

#[cfg(not(all(target_os = "linux", feature = "onion")))]
const UNSUPPORTED: &str =
    "Geräteprüfung und Übergabe benötigen ein lokales Linux-Gateway mit Onion-Unterstützung.";

#[cfg(not(all(target_os = "linux", feature = "onion")))]
pub(super) fn prepare(_: &Site, _: &File, _: &PlanArgs) -> Result<Change, String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
pub(super) async fn proof(
    _: &Site,
    _: &PlanArgs,
    _: &Review,
    _: i64,
) -> Result<ContentDigest, String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
pub(super) async fn apply(
    _: &Site,
    _: &PlanArgs,
    _: &Review,
    _: ContentDigest,
    _: i64,
) -> Result<Evidence, String> {
    Err(UNSUPPORTED.into())
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
pub(super) async fn readback(
    _: &Site,
    _: &PlanArgs,
    _: &Review,
    _: ContentDigest,
    _: i64,
) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}
