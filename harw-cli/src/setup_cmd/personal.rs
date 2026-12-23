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
    use harw_protocol::uia::AssistantSetupProposal;
    use harw_types::DeviceId;
    use serde_json::json;
    use std::{
        os::unix::fs::{FileTypeExt as _, MetadataExt as _},
        path::Path,
    };

    use super::*;
    use crate::{
        personal_uia_grant::{Target, require_delegate_owner},
        personal_uia_workbench::{self, setup::Transfer},
        setup_cmd::{
            bootstrap,
            flow::{Goal, PLAN_TTL, exact},
            journal::{Journal, Phase},
            local::{CHANGED, digest},
            proposals, selection,
        },
    };

    // The two commands are `MODEL_COMMAND` and `GRANT_COMMAND` of the graph.
    const UNAVAILABLE: &str = "Aktive UIA, aktuelle Owner-Mitgliedschaft, Sendefreigabe und Geräteschlüssel lokal prüfen. Modell festlegen: harw uia configure-personal-model --device DEVICE --instance INSTANCE --provider-id PROVIDER --model-id MODEL. Sendefreigabe erteilen: harw uia grant-personal --device DEVICE --instance INSTANCE --read-conversation --send-messages. Beide zeigen zuerst eine Vorschau und werden mit --confirm TOKEN bestätigt.";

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
        issued: i64,
    ) -> Result<Change, String> {
        let config = site.resolve(&site.document(root)?)?;
        Ok(resolved(site, root, args, &config, issued)?.0)
    }

    /// The snapshot belongs to an offered definition only.
    type Offer = (AssistantSetupProposal, Option<ContentDigest>);

    fn resolved(
        site: &Site,
        root: &File,
        args: &PlanArgs,
        config: &harw_config::ResolvedConfig,
        issued: i64,
    ) -> Result<(Change, Option<Offer>), String> {
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        let instance = args.instance.as_deref().ok_or(UNAVAILABLE)?;
        let source = if let Some(id) = args.source_receipt {
            let receipt = Journal::read(site, id)?.ok_or(CHANGED)?;
            if receipt.phase != Phase::Verified {
                return Err(CHANGED.into());
            }
            match (receipt.review.goal, receipt.evidence) {
                (Goal::Bootstrap, Evidence::BootstrapReady)
                    if receipt.installation == Some(site.installation(root)?) => {}
                // This receipt only attests the mode of the same home.
                // Recheck the whole bootstrap independently before sharing.
                (Goal::ProtectHome, Evidence::HomePrivate)
                    if (args.definition.is_some() || args.offer.is_some())
                        && receipt.review.after == Some(digest(&(site.scope, 0o700u32))?) => {}
                _ => return Err(CHANGED.into()),
            }
            bootstrap::verified(site, root)?;
            Some((id, receipt.observed))
        } else {
            None
        };
        let revision = site.revision(root, &site.document(root)?)?;
        let endpoint = endpoint(config)?;
        let prior = digest(&(revision, &device, instance, source, endpoint))?;
        let mut change = Change::check(
            prior,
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
        );
        if args.share_steps {
            if args.goal != Goal::Handoff || source.is_none() {
                return Err(CHANGED.into());
            }
            change.preview["shares_setup_steps"] = json!(true);
            change.preview["setup_steps_shared_with"] = json!("this_enrollment_only_until_revoked");
            change.preview["setup_steps_contents"] =
                json!("step_kinds_states_and_times_without_names_paths_or_addresses");
        }
        if args.definition.is_none() && args.offer.is_none() {
            return Ok((change, None));
        }
        if args.goal != Goal::Handoff || source.is_none() {
            return Err(CHANGED.into());
        }
        let (candidate, proposal, snapshot) = match (&args.definition, args.offer) {
            (Some(definition), None) => {
                let request = PlanArgs {
                    definition: Some(definition.clone()),
                    ..PlanArgs::new(Goal::SelectUia)
                };
                let (candidate, proposal, snapshot) =
                    selection::proposal(site, root, &request, issued.saturating_add(PLAN_TTL))?;
                (candidate, proposal, Some(snapshot))
            }
            (None, Some(goal)) => {
                let request = PlanArgs {
                    provider: args.provider.clone(),
                    model: args.model.clone(),
                    ..PlanArgs::new(goal)
                };
                let expected = args.expect_proposal.ok_or(CHANGED)?;
                let (candidate, proposal) =
                    proposals::matched(site, root, &request, issued, expected)?;
                (candidate, proposal, None)
            }
            _ => return Err(CHANGED.into()),
        };
        change.before = digest(&("harw.setup.handoff.proposal/v1", prior, &proposal, snapshot))?;
        change.preview["remote_setup_read"] =
            json!("historical_handoff_and_enrolled_device_proposal");
        change.preview["local_selection_preview"] = candidate.preview;
        change.preview["share_with_this_enrollment_only"] = json!(proposal);
        change.preview["changes_profile"] = json!(false);
        change.preview["requires_new_local_plan_and_operator_approval"] = json!(true);
        Ok((change, Some((proposal, snapshot))))
    }

    async fn target(
        site: &Site,
        args: &PlanArgs,
        review: &Review,
        deadline: i64,
    ) -> Result<(Target, Option<AssistantSetupProposal>), String> {
        let device = DeviceId::try_from_str(args.device.as_deref().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        let instance = args.instance.as_deref().ok_or(UNAVAILABLE)?;
        let mut offer = None;
        let target =
            Target::open_reviewed(&site.home, &device, Some(instance), |profile, config| {
                if profile != site.profile_name {
                    return Err(CHANGED.into());
                }
                let (change, next) =
                    resolved(site, &site.require_root()?, args, config, review.issued)?;
                if change.before != review.before {
                    return Err(CHANGED.into());
                }
                offer = next;
                exact(site, args, review, deadline)
            })
            .await
            .map_err(|_| UNAVAILABLE)?;
        exact(site, args, review, deadline)?;
        if target.profile_name() != site.profile_name || !target.record().is_active() {
            return Err(CHANGED.into());
        }
        let proposal = match (args.definition.as_deref(), offer) {
            (None, None) => None,
            (None, Some((proposal, None))) if args.offer.is_some() => Some(proposal),
            (Some(id), Some((proposal, Some(snapshot))))
                if target.record().definition.id == id
                    && target.record().definition.digest == snapshot =>
            {
                Some(proposal)
            }
            _ => return Err(CHANGED.into()),
        };
        Ok((target, proposal))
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
        let (target, proposal) = target(site, args, review, deadline).await?;
        if let Some(source) = args.source_receipt {
            return personal_uia_workbench::setup_handoff(
                &site.home,
                &target,
                Transfer(source, proposal, args.share_steps),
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
        let (target, proposal) = target(site, args, review, deadline).await?;
        exact(site, args, review, deadline)?;
        if let Some(source) = args.source_receipt {
            let until = jiff::Timestamp::from_second(deadline).map_err(|_| CHANGED)?;
            personal_uia_workbench::setup_handoff(
                &site.home,
                &target,
                Transfer(source, proposal, args.share_steps),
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
        let (target, proposal) = target(site, args, review, deadline).await?;
        let until = jiff::Timestamp::from_second(deadline).map_err(|_| CHANGED)?;
        personal_uia_workbench::verify_setup_handoff(
            &site.home,
            &target,
            Transfer(source, proposal, args.share_steps),
            approved,
            until,
        )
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
pub(super) fn prepare(_: &Site, _: &File, _: &PlanArgs, _: i64) -> Result<Change, String> {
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
