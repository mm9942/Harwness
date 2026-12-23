//! Approve one waiting device and issue its membership. Two separate
//! decisions. Neither restarts the gateway or creates an assistant grant.
//!
//! Where the gateway keeps a list of device requests, the approval goes
//! through that list, like `harw device requests`. A running gateway then takes
//! the device over without a restart.

use std::fs::File;

use harw_config::ResolvedConfig;
use harw_types::{ContentDigest, DeviceId};
use serde_json::{Value, json};

#[cfg(not(all(target_os = "linux", feature = "onion")))]
use crate::admin::enroll::approve_for_setup;
use crate::{
    admin::{
        enroll::{Pending, ServerIdentity, pending_for_setup, setup_binding, setup_server},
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

/// Binds what the approval through the request list depends on, and names it in
/// the preview. An open request of the same device changes nothing here.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn route(
    site: &Site,
    pending: &Pending,
    before: ContentDigest,
) -> Result<(ContentDigest, Value), String> {
    use harw_protocol::device_access::Term;

    let remote = crate::session_serve_remote::remote_state_dir(&site.home)?;
    let term = requests::prepared(&site.home, &remote, &requests::enrollment(pending)?)?;
    let mut preview = json!({
        "gateway_restart_needed":false, "through":"device_requests",
        "native_command":"harw device requests",
    });
    match term {
        Term::Seconds(seconds) => preview["duration_seconds"] = json!(seconds),
        Term::UntilRevoked => preview["until_revoked"] = json!(true),
    }
    Ok((
        digest(&("harw.setup.enroll.requests/v1", before, term))?,
        preview,
    ))
}

#[cfg(not(all(target_os = "linux", feature = "onion")))]
fn route(
    _site: &Site,
    _pending: &Pending,
    before: ContentDigest,
) -> Result<(ContentDigest, Value), String> {
    Ok((
        before,
        json!({
            "gateway_restart_needed":true, "native_command":"harw device set-tier",
        }),
    ))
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
        let before = digest(&(
            request.revision,
            tenant,
            request.binding,
            &pending.id,
            &pending.node_id,
            key(pending),
            "observer",
            false,
        ))?;
        let (before, route) = route(site, pending, before)?;
        let mut preview = json!({
            "operation":"approve_waiting_device", "device":pending.node_id,
            "node":pending.node_id, "label":pending.label,
            "fingerprint":pending.fingerprint(),
            "request_expires_at_unix":now().saturating_add(remaining),
            "tier":"observer", "approve":false, "creates_membership":false,
            "creates_assistant_grant":false, "restarts_gateway":false,
            "local_authhub_public_key_lookup":true,
        });
        if let (Some(preview), Value::Object(route)) = (preview.as_object_mut(), route) {
            preview.extend(route);
        }
        Ok(Change {
            before,
            after: Some(enrolled(
                tenant,
                &pending.node_id,
                &pending.node_id,
                &key(pending),
                "observer",
                false,
            )?),
            satisfied: false,
            preview,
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
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        let own_key = data_encoding::HEXLOWER_PERMISSIVE
            .decode(server.public_key_hex.as_bytes())
            .ok()
            .and_then(|key| harw_node_transport::node_key_fingerprint(&key));
        let enrollment = requests::enrollment(&request.pending)?;
        super::off_runtime(|| {
            requests::approve(&site.home, &remote, &enrollment, own_key, deadline, || {
                exact(site, args, &receipt.review, deadline)
            })
        })
    }
    #[cfg(not(all(target_os = "linux", feature = "onion")))]
    {
        approve_for_setup(
            &site.home,
            &remote,
            &server,
            &request.config.harness.admin.tenant,
            &request.pending.id,
            &request.pending.public_key,
        )
    }
}

/// The one list of device requests, which the running gateway also serves.
#[cfg(all(target_os = "linux", feature = "onion"))]
mod requests {
    use std::{
        fs::{File, OpenOptions},
        io::ErrorKind,
        os::unix::fs::OpenOptionsExt as _,
        path::Path,
        time::Duration,
    };

    use harw_node_listener::DeviceRegistry;
    use harw_protocol::device_access::{
        Approval, Choice, DecidedBy, Enrollment, Kind, MAX_ROWS, Reply, RequestId, Row, State, Term,
    };
    use harw_session_host::HostError;
    use harw_types::{NodeId, PermissionTier};

    use super::{CHANGED, Pending, REQUEST};
    use crate::{
        admin::enroll::approval_scan,
        device_access::{LocalOwner, default_term, take_worker_lock, worker_running},
        session_listener::PEERS_FILE,
        session_serve_remote::device_join::apply_waiting_at_start,
        setup_cmd::flow::now,
    };

    const LIST: &str =
        "Die Liste der Geräteanfragen ist nicht nutzbar. Mit harw device requests prüfen.";
    const DECIDED: &str = "Dieses Gerät ist schon bekannt oder seine Anfrage bereits entschieden. Mit harw device requests und harw device list prüfen.";
    const OPEN: &str = "Die Freigabe ist noch nicht wirksam. Mit harw device requests prüfen.";
    const PAUSE: Duration = Duration::from_millis(500);

    pub(super) fn enrollment(pending: &Pending) -> Result<Enrollment, String> {
        let enrollment = Enrollment {
            label: pending.label.clone(),
            node: NodeId::try_from_str(&pending.node_id).map_err(|_| REQUEST)?,
            public_key_hex: data_encoding::HEXLOWER.encode(&pending.public_key),
        };
        enrollment.validate().map_err(|_| REQUEST)?;
        Ok(enrollment)
    }

    /// The duration that an approval would give. Refuses a device that is
    /// known or whose request was decided: such a decision must never look as
    /// if nothing had happened.
    pub(super) fn prepared(
        home: &Path,
        remote: &Path,
        enrollment: &Enrollment,
    ) -> Result<Term, String> {
        let node = &enrollment.node;
        let known = approval_scan(&DeviceRegistry::new(remote))
            .map_err(|_| LIST)?
            .known()
            .any(|record| record.node_id == *node || record.device.as_str() == node.as_str());
        if known || decided(home, node)? {
            return Err(DECIDED.into());
        }
        default_term(remote, PermissionTier::Observer).map_err(|_| LIST.into())
    }

    fn owner(home: &Path) -> Result<LocalOwner, String> {
        LocalOwner::open(home, DecidedBy::Local).map_err(|_| LIST.into())
    }

    fn decided(home: &Path, node: &NodeId) -> Result<bool, String> {
        let owner = owner(home)?;
        let limit = u8::try_from(MAX_ROWS).map_err(|_| LIST)?;
        let mut after = None;
        loop {
            let Reply::Page(page) = owner.page(after, limit).map_err(|_| LIST)? else {
                return Err(LIST.into());
            };
            if page.rows.iter().any(|row| {
                row.kind == Kind::Join
                    && row.subject.node == *node
                    && matches!(
                        row.state,
                        State::Applying | State::Applied | State::Refused | State::Failed
                    )
            }) {
                return Ok(true);
            }
            after = page.more;
            if after.is_none() {
                return Ok(false);
            }
        }
    }

    /// Reviewing a request needs a pin file. An empty one gives nobody access.
    /// An existing file is never touched, nor anything of a running gateway.
    fn ensure_pins(remote: &Path) -> Result<(), String> {
        let path = remote.join(PEERS_FILE);
        match path.symlink_metadata() {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(LIST.into()),
        }
        let Some(_worker) = take_worker_lock(remote).map_err(|_| LIST)? else {
            return Ok(());
        };
        // Both guards end here, before the request list takes its own.
        let _policy = DeviceRegistry::new(remote)
            .lock_policy_for_write()
            .map_err(|_| LIST)?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file
                .sync_all()
                .and_then(|()| File::open(remote)?.sync_all())
                .map_err(|_| LIST.into()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(_) => Err(LIST.into()),
        }
    }

    /// New devices need a running gateway, or its worker lock in its place.
    /// The lock is held for this one call only.
    fn call(
        remote: &Path,
        call: impl FnOnce() -> Result<Reply, HostError>,
    ) -> Result<Reply, HostError> {
        let _worker = take_worker_lock(remote)?;
        call()
    }

    fn read(owner: &LocalOwner, id: &RequestId) -> Result<Row, String> {
        match owner.get(id.clone()) {
            Ok(Reply::Row { row, .. }) => Ok(row),
            _ => Err(OPEN.into()),
        }
    }

    /// Proposes, reviews and decides exactly once. After the decision only the
    /// request is read, whatever the answer was. `check` compares the reviewed
    /// step with the present state again.
    pub(super) fn approve(
        home: &Path,
        remote: &Path,
        enrollment: &Enrollment,
        own_key: Option<[u8; 32]>,
        deadline: i64,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let term = prepared(home, remote, enrollment)?;
        check()?;
        ensure_pins(remote)?;
        let owner = owner(home)?;
        let proposed = call(remote, || owner.propose(enrollment.clone())).map_err(|_| LIST)?;
        let Reply::Row { row, .. } = proposed else {
            return Err(LIST.into());
        };
        let key = data_encoding::HEXLOWER
            .decode(enrollment.public_key_hex.as_bytes())
            .map_err(|_| REQUEST)?;
        if row.kind != Kind::Join
            || row.state != State::Open
            || row.subject.node != enrollment.node
            || row.subject.key_code != crate::admin::enroll::fingerprint(&key)
        {
            return Err(CHANGED.into());
        }
        let choice = Choice::Approve(Approval {
            term,
            role: Some(PermissionTier::Observer),
            approvals: false,
            assistant: None,
        });
        let reviewed = call(remote, || {
            owner.review(row.id.clone(), row.revision, choice.clone())
        })
        .map_err(|_| LIST)?;
        let Reply::Reviewed {
            row: shown,
            review,
            after,
            ..
        } = reviewed
        else {
            return Err(LIST.into());
        };
        if shown != row || after != choice {
            return Err(CHANGED.into());
        }
        check()?;
        let sent = call(remote, || {
            owner.decide(row.id.clone(), row.revision, after, review)
        });
        let mut row = match sent {
            Ok(Reply::Row { row, .. }) => row,
            _ => read(&owner, &row.id)?,
        };
        if row.state == State::Applying && matches!(worker_running(remote), Ok(false)) {
            // It takes the worker lock itself. Whatever it reports, the request
            // says how far it came.
            let _ = apply_waiting_at_start(home, remote, own_key);
            row = read(&owner, &row.id)?;
        }
        while row.state == State::Applying
            && now() < deadline
            && matches!(worker_running(remote), Ok(true))
        {
            std::thread::sleep(PAUSE);
            // An unreadable list says nothing about the request.
            row = read(&owner, &row.id).unwrap_or(row);
        }
        if row.state == State::Applied {
            Ok(())
        } else {
            Err(OPEN.into())
        }
    }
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

#[cfg(all(test, target_os = "linux", feature = "onion"))]
mod tests {
    use std::path::{Path, PathBuf};

    use harw_node_listener::DeviceRegistry;
    use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
    use harw_protocol::device_access::{DecidedBy, Enrollment, Kind, Reply, Row, State};
    use harw_types::{NodeId, PermissionTier};

    use super::{now, requests};
    use crate::{
        device_access::{LocalOwner, take_worker_lock},
        session_listener::PEERS_FILE,
        session_serve::private_dir,
        session_serve_remote::remote_state_dir,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const GATEWAY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [9; ML_DSA_65_PUBLIC_KEY_LEN];
    const PHONE: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [7; ML_DSA_65_PUBLIC_KEY_LEN];

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        remote: PathBuf,
        phone: Enrollment,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let temp = tempfile::tempdir()?;
            let home = temp.path().canonicalize()?.join("home");
            private_dir(&home)?;
            private(
                &home.join("config.toml"),
                "[session_listener]\nnode_id = \"gateway\"\n[admin]\ntenant = \"tenant\"\n",
            )?;
            let remote = remote_state_dir(&home)?;
            private_dir(&remote)?;
            let hash = blake3::hash(&PHONE).to_hex();
            let id = hash.as_str().get(..32).ok_or("node ID")?;
            Ok(Self {
                _temp: temp,
                home,
                remote,
                phone: Enrollment {
                    label: "Phone".to_owned(),
                    node: NodeId::try_from_str(format!("phone-{id}"))?,
                    public_key_hex: data_encoding::HEXLOWER.encode(&PHONE),
                },
            })
        }

        fn approve(&self, deadline: i64, check: Result<(), String>) -> Result<(), String> {
            let key = node_key_fingerprint(&GATEWAY);
            requests::approve(&self.home, &self.remote, &self.phone, key, deadline, || {
                check.clone()
            })
        }

        fn joins(&self) -> TestResult<Vec<Row>> {
            let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
            let Reply::Page(page) = owner.page(None, 20)? else {
                return Err("page".into());
            };
            Ok(page
                .rows
                .into_iter()
                .filter(|row| row.kind == Kind::Join)
                .collect())
        }
    }

    fn private(path: &Path, text: &str) -> TestResult {
        let options = harw_fsutil::AtomicWriteOptions::private();
        harw_fsutil::write_atomic(path, text.as_bytes(), options)?;
        Ok(())
    }

    fn registered(remote: &Path) -> TestResult<usize> {
        Ok(DeviceRegistry::new(remote).scan()?.records.len())
    }

    #[test]
    fn an_open_request_changes_nothing_and_is_approved_once() -> TestResult {
        let f = Fixture::new()?;
        private(&f.remote.join(PEERS_FILE), "")?;
        let term = requests::prepared(&f.home, &f.remote, &f.phone)?;
        // The same device already asked, for example with its code.
        {
            let _gateway = take_worker_lock(&f.remote)?.ok_or("worker lock")?;
            LocalOwner::open(&f.home, DecidedBy::Local)?.propose(f.phone.clone())?;
        }
        assert_eq!(f.joins()?.len(), 1);
        assert_eq!(requests::prepared(&f.home, &f.remote, &f.phone)?, term);

        // A changed step ends before any decision.
        assert!(f.approve(now() + 60, Err("changed".to_owned())).is_err());
        assert_eq!(f.joins()?.first().map(|row| row.state), Some(State::Open));
        assert_eq!(registered(&f.remote)?, 0);

        // No gateway runs, so the approval takes effect here.
        f.approve(now() + 60, Ok(()))?;
        assert_eq!(f.joins()?.len(), 1);
        assert_eq!(
            f.joins()?.first().map(|row| row.state),
            Some(State::Applied)
        );
        let scan = DeviceRegistry::new(&f.remote).scan()?;
        let [record] = scan.records.as_slice() else {
            return Err("one device".into());
        };
        assert_eq!(record.node_id, f.phone.node);
        assert_eq!(record.tier, PermissionTier::Observer);
        assert!(!record.approve_optin && !record.revoked);
        assert!(requests::prepared(&f.home, &f.remote, &f.phone).is_err());
        Ok(())
    }

    #[test]
    fn the_first_device_needs_no_earlier_request() -> TestResult {
        let f = Fixture::new()?;
        f.approve(now() + 60, Ok(()))?;
        assert_eq!(registered(&f.remote)?, 1);
        Ok(())
    }

    #[test]
    fn a_running_gateway_applies_it_and_a_decision_is_never_repeated() -> TestResult {
        let f = Fixture::new()?;
        // A review needs the pin file that every running gateway has.
        private(&f.remote.join(PEERS_FILE), "")?;
        // The held lock stands for a gateway that has not applied it yet.
        let _gateway = take_worker_lock(&f.remote)?.ok_or("worker lock")?;
        assert!(f.approve(now() + 1, Ok(())).is_err());
        let rows = f.joins()?;
        assert_eq!(rows.first().map(|row| row.state), Some(State::Applying));
        assert_eq!(registered(&f.remote)?, 0);

        // The decided request now makes the step differ from its review.
        assert!(requests::prepared(&f.home, &f.remote, &f.phone).is_err());
        assert!(f.approve(now() + 60, Ok(())).is_err());
        assert_eq!(f.joins()?, rows);
        Ok(())
    }

    #[test]
    fn the_enrollment_no_longer_asks_for_a_restart() {
        use crate::setup_cmd::flow::Evidence;

        assert_eq!(
            Evidence::DeviceEnrolled.next(),
            "issue_membership_separately"
        );
    }
}
