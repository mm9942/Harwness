//! Approve one waiting device and issue its membership. Two separate
//! decisions. Neither restarts the gateway or creates an assistant grant.

use std::fs::File;

use harw_config::ResolvedConfig;
use harw_types::{ContentDigest, DeviceId};
use serde_json::json;

use crate::{
    admin::{
        enroll::{
            Pending, ServerIdentity, approve_for_setup, pending_for_setup, setup_binding,
            setup_server,
        },
        membership::{MembershipRow, MembershipView, Registry},
    },
    setup_cmd::{
        flow::{
            BAD_ARGS, Change, Effect, Evidence, Goal, Identifiers, LocalRequest, NO_IDENTIFIERS,
            PlanArgs, Proof, Review, StepAdapter, exact, now, private_home,
        },
        journal::{Journal, Phase, Receipt},
        local::{CHANGED, Site, digest},
    },
};

use super::settle;

const REQUEST: &str = "Keine wartende, noch gültige Anfrage dieses Geräts. Auf dem Gerät neu anfragen und harw admin serve prüfen.";
const DIRECTORY: &str =
    "Geräteverzeichnis fehlt oder ist nicht privat. Das Gateway zuerst einmal starten.";
const SERVER: &str =
    "Serverschlüssel oder Verwaltungsseite nicht bestätigt. Mit harw admin status prüfen.";
const ENROLLED: &str =
    "Gerät nicht eindeutig eingetragen oder widerrufen. Mit harw device list prüfen.";
const MEMBERSHIP: &str =
    "Mitgliedschaft nicht eindeutig. Mit harw admin membership issue ausdrücklich entscheiden.";

const DEVICE: Identifiers = Identifiers {
    device: true,
    ..NO_IDENTIFIERS
};

fn device(args: &PlanArgs) -> Result<DeviceId, String> {
    let id = args.device.as_deref().ok_or(BAD_ARGS)?;
    DeviceId::try_from_str(id).map_err(|_| BAD_ARGS.into())
}

fn registry(site: &Site) -> Result<Registry, String> {
    crate::session_serve_remote::remote_state_dir(&site.home)
        .and_then(Registry::open)
        .map_err(|_| DIRECTORY.into())
}

fn view(site: &Site, device: &DeviceId) -> Result<MembershipView, String> {
    registry(site)?
        .setup_view(device)
        .map_err(|_| ENROLLED.into())
}

/// The state after an approval, as both gateway stores will show it.
fn enrolled(
    tenant: &str,
    device: &str,
    node: &str,
    fingerprint: &str,
    tier: &str,
    approve: bool,
) -> Result<ContentDigest, String> {
    digest(&(
        "harw.setup.enrolled/v1",
        tenant,
        device,
        node,
        fingerprint,
        tier,
        approve,
    ))
}

fn key(request: &Pending) -> String {
    blake3::hash(&request.public_key).to_hex().to_string()
}

struct Request {
    config: ResolvedConfig,
    revision: ContentDigest,
    binding: ContentDigest,
    pending: Pending,
}

fn request(site: &Site, root: &File, args: &PlanArgs) -> Result<Request, String> {
    // Without it the approval could not be read back independently.
    registry(site)?;
    let document = site.document(root)?;
    let config = site.resolve(&document)?;
    let (binding, pending) = pending_for_setup(
        &site.home,
        &config.harness.admin.tenant,
        device(args)?.as_str(),
    )
    .map_err(|_| REQUEST)?;
    Ok(Request {
        revision: site.revision(root, &document)?,
        config,
        binding,
        pending,
    })
}

pub(in crate::setup_cmd) struct EnrollDeviceStep;

impl StepAdapter for EnrollDeviceStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        DEVICE.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        let request = request(site, private_home(root)?, args)?;
        let tenant = request.config.harness.admin.tenant.as_str();
        let pending = &request.pending;
        let remaining = i64::try_from(pending.remaining_secs()).map_err(|_| REQUEST)?;
        Ok(Change {
            before: digest(&(
                request.revision,
                tenant,
                request.binding,
                &pending.id,
                &pending.node_id,
                key(pending),
                "observer",
                false,
            ))?,
            after: Some(enrolled(
                tenant,
                &pending.node_id,
                &pending.node_id,
                &key(pending),
                "observer",
                false,
            )?),
            satisfied: false,
            preview: json!({
                "operation":"approve_waiting_device", "device":pending.node_id,
                "node":pending.node_id, "label":pending.label,
                "fingerprint":pending.fingerprint(),
                "request_expires_at_unix":now().saturating_add(remaining),
                "tier":"observer", "approve":false, "creates_membership":false,
                "creates_assistant_grant":false, "gateway_restart_needed":true,
                "restarts_gateway":false, "local_authhub_public_key_lookup":true,
                "native_command":"harw device set-tier",
            }),
        })
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(enroll(site, args, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        _root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        let Ok(view) = view(site, &device(args)?) else {
            return Ok(None);
        };
        let live = enrolled(
            &view.tenant,
            &view.device,
            &view.node,
            &view.fingerprint,
            crate::device_cmd::tier_name(view.tier),
            view.approve_optin,
        )?;
        Ok((Some(live) == receipt.review.after).then_some(Evidence::DeviceEnrolled))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::DeviceEnrolled) | (Phase::Blocked, Evidence::NotApplied)
        )
    }

    fn needs_proof(&self) -> bool {
        true
    }

    fn proof<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        review: &'a Review,
        deadline: i64,
    ) -> Proof<'a> {
        Box::pin(async move {
            let request = request(site, &site.require_root()?, args)?;
            Ok(confirmed(site, args, review, &request, deadline).await?.1)
        })
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }
}

/// The current server key must be the one under which the request was
/// verified. A request for an earlier key is never approved for this one.
async fn confirmed(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
    request: &Request,
    deadline: i64,
) -> Result<(ServerIdentity, ContentDigest), String> {
    exact(site, args, review, deadline)?;
    let server = setup_server(&site.home, &request.config)
        .await
        .map_err(|_| SERVER)?;
    if setup_binding(&server, &request.config.harness.admin.tenant) != request.binding {
        return Err(CHANGED.into());
    }
    let proof = digest(&(
        "harw.setup.enroll/v1",
        &server.node_id,
        &server.public_key_hex,
        &request.pending.id,
        key(&request.pending),
    ))?;
    exact(site, args, review, deadline)?;
    Ok((server, proof))
}

async fn enroll(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    let attempt = approve(site, args, receipt, deadline).await;
    settle(site, args, receipt, attempt)
}

async fn approve(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<(), String> {
    let request = request(site, &site.require_root()?, args)?;
    let (server, proof) = confirmed(site, args, &receipt.review, &request, deadline).await?;
    if receipt.proof != Some(proof) {
        return Err(CHANGED.into());
    }
    let remote = crate::session_serve_remote::remote_state_dir(&site.home)?;
    exact(site, args, &receipt.review, deadline)?;
    approve_for_setup(
        &site.home,
        &remote,
        &server,
        &request.config.harness.admin.tenant,
        &request.pending.id,
        &request.pending.public_key,
    )
}

pub(in crate::setup_cmd) struct DeviceMembershipStep;

/// An existing row, or the user a new one will name. None mints one.
fn subject(view: &MembershipView) -> Result<Option<&String>, String> {
    match (&view.row, view.users.as_slice()) {
        (MembershipRow::Active { user, .. }, _) => Ok(Some(user)),
        (MembershipRow::Missing, []) => Ok(None),
        (MembershipRow::Missing, [user]) => Ok(Some(user)),
        _ => Err(MEMBERSHIP.into()),
    }
}

fn membership(
    view: &MembershipView,
    user: Option<&String>,
    issued: u64,
) -> Result<ContentDigest, String> {
    digest(&(
        "harw.setup.membership/v1",
        &view.device,
        &view.node,
        &view.tenant,
        &view.fingerprint,
        user,
        issued,
    ))
}

impl StepAdapter for DeviceMembershipStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        DEVICE.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        private_home(root)?;
        let view = view(site, &device(args)?)?;
        let user = subject(&view)?;
        let (satisfied, issued) = match view.row {
            MembershipRow::Active { issued, .. } => (true, issued),
            _ => (false, view.revision.checked_add(1).ok_or(MEMBERSHIP)?),
        };
        Ok(Change {
            before: digest(&("harw.setup.membership-review/v1", site.scope, &view, user))?,
            after: Some(membership(&view, user, issued)?),
            satisfied,
            preview: json!({
                "operation":"issue_device_membership", "device":view.device, "node":view.node,
                "tenant":view.tenant, "fingerprint":view.fingerprint,
                "user":user.map_or("new", String::as_str),
                "joins_existing_user":!satisfied && user.is_some(),
                "changes_gateway_rights":false, "creates_assistant_grant":false,
                "native_command":"harw admin membership issue",
            }),
        })
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(async move {
            let attempt = issue(site, args, receipt, deadline);
            settle(site, args, receipt, attempt)
        })
    }

    fn reconcile(
        &self,
        site: &Site,
        _root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        let Ok(view) = view(site, &device(args)?) else {
            return Ok(None);
        };
        let MembershipRow::Active { user, issued } = &view.row else {
            return Ok(None);
        };
        // A new user has no name in the review, only its exact revision.
        let expected = receipt.review.after;
        let matches = expected == Some(membership(&view, Some(user), *issued)?)
            || expected == Some(membership(&view, None, *issued)?);
        Ok(matches.then_some(Evidence::MembershipIssued))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::MembershipIssued) | (Phase::Blocked, Evidence::NotApplied)
        )
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn local_identifiers(&self) -> bool {
        false
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }
}

fn issue(site: &Site, args: &PlanArgs, receipt: &Receipt, deadline: i64) -> Result<(), String> {
    let review = &receipt.review;
    exact(site, args, review, deadline)?;
    if review.satisfied {
        return Ok(());
    }
    let device = device(args)?;
    let view = view(site, &device)?;
    let user = subject(&view)?.cloned();
    let issued = view.revision.checked_add(1).ok_or(MEMBERSHIP)?;
    if Some(membership(&view, user.as_ref(), issued)?) != review.after {
        return Err(CHANGED.into());
    }
    let registry = registry(site)?;
    exact(site, args, review, deadline)?;
    registry
        .issue_for_setup(&site.home, &device, &view, user)
        .map(|_| ())
}
