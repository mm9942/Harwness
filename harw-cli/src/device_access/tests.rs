//! The request list with real policy, membership and list files. Only the
//! assistant stores and the running gateway are replaced.

use std::{
    collections::BTreeMap,
    fs::{OpenOptions, Permissions},
    io::Write as _,
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use harw_node_listener::{IdentityMapper as _, RegistryIdentityMapper};
use harw_node_transport::{AuthenticatedPeer, ML_DSA_65_PUBLIC_KEY_LEN, PROTOCOL_VERSION};
use harw_protocol::uia::{AssistantScope, DefinitionRef};
use harw_session_host::{
    ConnectionId,
    uia_catalog::{PersonalUiaRecord, PersonalUiaState},
    uia_grants::{MAX_TIMED_GRANT, UNTIL_REVOKED},
};
use harw_types::SessionId;

use super::{
    assistant::{Inventory, is_gone},
    terms::renewable,
    worker::Pauses,
    *,
};
use crate::{
    session_listener::PEERS_FILE,
    test_support::{TestError, TestResult, ctx, some_or},
};

const USER: &str = "u_10000000000000000000000000000000";
const TENANT: &str = "tenant";
const INSTANCE: &str = "uia-example";
/// Device, key byte, tier, approval permission and membership.
const DEVICES: [(&str, u8, PermissionTier, bool, bool); 3] = [
    ("boss", 1, PermissionTier::Owner, true, true),
    ("phone", 2, PermissionTier::Operator, false, true),
    ("tablet", 3, PermissionTier::Observer, false, false),
];
const READ: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
];
const CHAT: &[AssistantCapability] = &[
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
];

fn write(path: &Path, bytes: &[u8]) -> TestResult {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(ctx("open fixture file"))?;
    file.write_all(bytes).map_err(ctx("write fixture file"))
}

fn key(byte: u8) -> Vec<u8> {
    vec![byte; ML_DSA_65_PUBLIC_KEY_LEN]
}

fn pin(byte: u8) -> [u8; 32] {
    *blake3::hash(&key(byte)).as_bytes()
}

fn pin_line(node: &str, key: &[u8]) -> String {
    format!("{node}|{}\n", data_encoding::HEXLOWER.encode(key))
}

fn device_id(text: &str) -> TestResult<DeviceId> {
    DeviceId::try_from_str(text).map_err(ctx("device ID"))
}

fn node_id(text: &str) -> TestResult<NodeId> {
    NodeId::try_from_str(text).map_err(ctx("node ID"))
}

fn after(seconds: i64) -> TestResult<Timestamp> {
    Timestamp::from_second(unix_now() + seconds).map_err(ctx("fixture time"))
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

type Grants = BTreeMap<String, (PersonalUiaGrantState, Option<Timestamp>)>;

/// The grant store of one assistant, with the revision check of the real one.
struct FakeAssistants {
    record: PersonalUiaRecord,
    grants: Mutex<Grants>,
    calls: Mutex<usize>,
    /// The grant slot is taken.
    busy: Mutex<bool>,
    /// The write succeeds, but its answer is lost.
    lost: Mutex<bool>,
    /// The assistant is paused or cannot be read.
    hidden: Mutex<bool>,
    /// The assistant is retired or released.
    gone: Mutex<bool>,
}

impl Assistants for FakeAssistants {
    fn list(&self) -> Result<Inventory, HostError> {
        if *lock(&self.gone) {
            return Ok(Inventory {
                gone: vec![self.record.instance.clone()],
                ..Inventory::default()
            });
        }
        if *lock(&self.hidden) {
            return Ok(Inventory::default());
        }
        let grants = lock(&self.grants)
            .iter()
            .map(|(device, (state, changed_at))| {
                DeviceId::try_from_str(device)
                    .map(|device| (device, state.clone(), *changed_at))
                    .map_err(|_| HostError::NotFound)
            })
            .collect::<Result<_, _>>()?;
        Ok(Inventory {
            mounted: vec![Mounted {
                record: self.record.clone(),
                name: "Assistant".into(),
                grants,
            }],
            ..Inventory::default()
        })
    }

    fn apply(
        &self,
        device: &DeviceId,
        instance: &AssistantInstanceId,
        reviewed: &ReviewedGrant,
        permissions: &[AssistantCapability],
        end: End,
    ) -> Result<(), HostError> {
        *lock(&self.calls) += 1;
        if *lock(&self.busy) {
            return Err(HostError::Busy("personal UIA grant is busy".into()));
        }
        let mut grants = lock(&self.grants);
        let stored = grants
            .get(device.as_str())
            .map(|(state, _)| state.revision);
        if stored != reviewed.grant_revision || *instance != self.record.instance.instance_id {
            return Err(changed());
        }
        let revision = stored.map_or(1, |revision| revision.get() + 1);
        let state = PersonalUiaGrantState {
            node: reviewed.node.clone(),
            key_fingerprint: reviewed.key_fingerprint,
            membership_revision: reviewed.membership_revision.ok_or(HostError::Revoked)?,
            revision: NonZeroU64::new(revision).ok_or(HostError::Revoked)?,
            expires_at: match end {
                End::At(unix) => Timestamp::from_second(unix).map_err(|_| HostError::Revoked)?,
                End::UntilRevoked => UNTIL_REVOKED,
            },
            capabilities: normalized_permissions(permissions)?,
            revoked: false,
        };
        grants.insert(device.as_str().to_owned(), (state, Some(Timestamp::now())));
        if *lock(&self.lost) {
            return Err(HostError::Storage("answer lost".into()));
        }
        Ok(())
    }
}

/// Changes the real registry like the gateway does. Its exclusive policy lock
/// would block forever if a shared one were still held here.
struct FakeEffects {
    remote_dir: PathBuf,
    waiting: Mutex<Vec<Enrollment>>,
    calls: Mutex<usize>,
    restart: Mutex<bool>,
}

impl FakeEffects {
    fn started(&self) -> Result<DeviceRegistry, HostError> {
        *lock(&self.calls) += 1;
        if *lock(&self.restart) {
            return Err(HostError::Busy(RESTART_REQUIRED.into()));
        }
        Ok(DeviceRegistry::new(&self.remote_dir))
    }
}

fn unix(end: End) -> Option<i64> {
    match end {
        End::At(unix) => Some(unix),
        End::UntilRevoked => None,
    }
}

impl DeviceEffect for FakeEffects {
    fn role_ends(&self) -> Result<Vec<(DeviceRecord, End)>, HostError> {
        let registry = DeviceRegistry::new(&self.remote_dir);
        let scan = registry
            .scan_bounded(MAX_POLICY_BYTES)
            .map_err(|_| unreadable())?;
        let mut ends = Vec::new();
        for record in scan.known() {
            if let Some(end) = registry
                .role_end(&record.device)
                .map_err(|_| unreadable())?
            {
                ends.push((record.clone(), End::At(end)));
            }
        }
        Ok(ends)
    }

    fn waiting(&self) -> Result<Vec<Enrollment>, HostError> {
        Ok(lock(&self.waiting).clone())
    }

    fn apply_role(
        &self,
        device: &DeviceId,
        role: PermissionTier,
        end: End,
    ) -> Result<(), HostError> {
        self.started()?
            .set_role(device, role, unix(end))
            .map(drop)
            .map_err(|_| HostError::Busy("role".into()))
    }

    fn apply_join(
        &self,
        enrollment: &Enrollment,
        role: PermissionTier,
        approvals: bool,
        end: End,
    ) -> Result<(), HostError> {
        let failed = || HostError::Busy("join".into());
        let registry = self.started()?;
        let device =
            DeviceId::try_from_str(enrollment.node.as_str()).map_err(|_| failed())?;
        registry
            .set_role_end(&device, unix(end))
            .map_err(|_| failed())?;
        let pins = self.remote_dir.join(PEERS_FILE);
        let mut text = std::fs::read_to_string(&pins).map_err(|_| failed())?;
        text.push_str(&format!(
            "{}|{}\n",
            enrollment.node.as_str(),
            enrollment.public_key_hex
        ));
        write(&pins, text.as_bytes()).map_err(|_| failed())?;
        registry
            .enroll(&DeviceRecord {
                node_id: enrollment.node.clone(),
                device,
                tenant: TenantId::try_from_str(TENANT).map_err(|_| failed())?,
                tier: role,
                revoked: false,
                label: enrollment.label.clone(),
                approve_optin: approvals,
            })
            .map_err(|_| failed())
    }

    fn profile(&self) -> Result<String, HostError> {
        Ok("HARW:PROFILE".into())
    }
}

struct Fixture {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    assistants: Arc<FakeAssistants>,
    effects: Arc<FakeEffects>,
    desk: Arc<Desk>,
}

/// Run a write as the host does. A refusal must never look like a write.
fn admitted(write: &mut dyn FnMut() -> Result<(), HostError>) -> Result<(), HostError> {
    write()
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let private = || {
            tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir()
                .map_err(ctx("temporary directory"))
        };
        let (root, home) = (private()?, private()?);
        let mut pins = String::new();
        let mut bindings = Vec::new();
        let devices = DeviceRegistry::new(root.path());
        for (name, byte, tier, approve_optin, member) in DEVICES {
            let node = format!("{name}-node");
            pins.push_str(&pin_line(&node, &key(byte)));
            devices
                .enroll(&DeviceRecord {
                    node_id: node_id(&node)?,
                    device: device_id(name)?,
                    tenant: TenantId::try_from_str(TENANT).map_err(ctx("tenant"))?,
                    tier,
                    revoked: false,
                    label: format!("{name} device"),
                    approve_optin,
                })
                .map_err(ctx("enroll fixture device"))?;
            if member {
                bindings.push(serde_json::json!({
                    "user": USER,
                    "device": {
                        "node": node, "device": name, "tenant": TENANT, "fingerprint": pin(byte)
                    },
                    "issued_revision": bindings.len() + 1,
                    "revoked_revision": null
                }));
            }
        }
        write(&root.path().join(PEERS_FILE), pins.as_bytes())?;
        write(&root.path().join("user-device-membership-v1.lock"), b"")?;
        let state = serde_json::json!({
            "version": 1, "revision": bindings.len(), "bindings": bindings
        });
        write(
            &root.path().join("user-device-membership-v1.json"),
            &serde_json::to_vec(&state).map_err(ctx("encode memberships"))?,
        )?;
        let coordinator = node_id("gateway")?;
        let assistants = Arc::new(FakeAssistants {
            record: PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                profile_policy: None,
                instance: AssistantInstanceKey {
                    instance_id: AssistantInstanceId::parse(INSTANCE).map_err(ctx("instance"))?,
                    scope: AssistantScope {
                        issuer: coordinator.clone(),
                        issuer_key_fingerprint: [9; 32],
                        tenant: TenantId::try_from_str(TENANT).map_err(ctx("tenant"))?,
                        user_id: USER.into(),
                    },
                },
                coordinator_node: coordinator.clone(),
                coordinator_key: [9; 32],
                canonical_session: SessionId::new(),
                definition: DefinitionRef {
                    id: "fixture.agent.personal@1".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"fixture definition"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: None,
            },
            grants: Mutex::default(),
            calls: Mutex::default(),
            busy: Mutex::default(),
            lost: Mutex::default(),
            hidden: Mutex::default(),
            gone: Mutex::default(),
        });
        let effects = Arc::new(FakeEffects {
            remote_dir: root.path().to_path_buf(),
            waiting: Mutex::default(),
            calls: Mutex::default(),
            restart: Mutex::default(),
        });
        let desk = Arc::new(desk(root.path(), home.path(), &assistants, Some(&effects))?);
        Ok(Self {
            root,
            home,
            assistants,
            effects,
            desk,
        })
    }

    /// The same files opened by another process.
    fn reopened(&self, running: bool) -> TestResult<Arc<Desk>> {
        let effects = running.then_some(&self.effects);
        desk(self.root.path(), self.home.path(), &self.assistants, effects).map(Arc::new)
    }

    fn devices(&self) -> DeviceRegistry {
        DeviceRegistry::new(self.root.path())
    }

    fn member(&self, device: &str) -> TestResult<VerifiedUserMembership> {
        self.desk
            .registry
            .owner_provisioning_membership(&device_id(device)?)
            .map_err(ctx("fixture membership"))
    }

    /// Store a grant as an earlier approval would have, changed long ago.
    fn grant(&self, device: &str, revision: u64, expires_at: Timestamp) -> TestResult {
        let member = self.member(device)?;
        let state = PersonalUiaGrantState {
            node: member.node,
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision: some_or(NonZeroU64::new(revision), "grant revision")?,
            expires_at,
            capabilities: CHAT.to_vec(),
            revoked: false,
        };
        let changed_at = Some(after(-40 * DAY)?);
        lock(&self.assistants.grants).insert(device.to_owned(), (state, changed_at));
        Ok(())
    }

    fn stored_grant(&self, device: &str) -> TestResult<PersonalUiaGrantState> {
        some_or(
            lock(&self.assistants.grants)
                .get(device)
                .map(|(state, _)| state.clone()),
            "stored grant",
        )
    }

    fn revoke_grant(&self, device: &str) {
        if let Some((state, _)) = lock(&self.assistants.grants).get_mut(device) {
            state.revoked = true;
            state.revision = state.revision.saturating_add(1);
        }
    }

    fn caller(&self, device: &str, byte: u8) -> TestResult<Caller> {
        let peer = AuthenticatedPeer {
            node_id: node_id(&format!("{device}-node"))?,
            protocol_version: PROTOCOL_VERSION,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(ctx("fixture runtime"))?;
        let mapper = RegistryIdentityMapper::new(self.root.path());
        let mut identity = runtime
            .block_on(mapper.map(&peer, ConnectionId::next()))
            .map_err(ctx("fixture identity"))?;
        identity.authenticated_key_fingerprint = Some(pin(byte));
        let owner = identity.principal.tier() == PermissionTier::Owner && identity.caps.approve;
        Ok(Caller { identity, owner })
    }

    fn pass(&self) -> bool {
        self.desk.pass(&mut Pauses::new())
    }

    fn open(&self) -> TestResult<Vec<Stored>> {
        Ok(self.desk.ledger.load().map_err(ctx("list"))?.open)
    }

    /// The only open row after one pass of the worker.
    fn created(&self) -> TestResult<Row> {
        self.pass();
        let mut open = self.open()?;
        assert_eq!(open.len(), 1);
        some_or(open.pop(), "open row").map(|stored| stored.row)
    }

    fn row(&self, id: &RequestId) -> TestResult<Row> {
        let book = self.desk.ledger.load().map_err(ctx("list"))?;
        some_or(book.find(id).map(|stored| stored.row.clone()), "stored row")
    }
}

fn desk(
    remote_dir: &Path,
    home: &Path,
    assistants: &Arc<FakeAssistants>,
    effects: Option<&Arc<FakeEffects>>,
) -> TestResult<Desk> {
    Ok(Desk {
        home: home.to_path_buf(),
        remote_dir: remote_dir.to_path_buf(),
        profile: "default".into(),
        node: node_id("gateway")?,
        ledger: Ledger::new(remote_dir),
        registry: Arc::new(
            Registry::open(remote_dir.to_path_buf()).map_err(ctx("open memberships"))?,
        ),
        assistants: Arc::clone(assistants) as Arc<dyn Assistants>,
        effects: effects.map(|effects| Arc::clone(effects) as Arc<dyn DeviceEffect>),
    })
}

/// Everything a row shows, for the given duration.
fn approve(row: &Row, term: Term) -> Choice {
    Choice::Approve(Approval {
        term,
        role: row.requested_role,
        approvals: false,
        assistant: row.assistant.clone(),
    })
}

fn review(desk: &Desk, by: Asker<'_>, row: &Row, choice: &Choice) -> Result<Reply, HostError> {
    desk.call(
        by,
        &Command::Review {
            id: row.id.clone(),
            revision: row.revision,
            choice: choice.clone(),
        },
        &admitted,
    )
}

fn digest(desk: &Desk, by: Asker<'_>, row: &Row, choice: &Choice) -> TestResult<ContentDigest> {
    match review(desk, by, row, choice).map_err(ctx("review"))? {
        Reply::Reviewed { review, .. } => Ok(review),
        other => Err(TestError::Unexpected(format!("{other:?}"))),
    }
}

fn decide_with(
    desk: &Desk,
    by: Asker<'_>,
    row: &Row,
    choice: &Choice,
    review: ContentDigest,
) -> Result<Row, HostError> {
    let command = Command::Decide {
        id: row.id.clone(),
        revision: row.revision,
        choice: choice.clone(),
        review,
    };
    match desk.call(by, &command, &admitted)? {
        Reply::Row { row, .. } => Ok(row),
        _ => Err(HostError::Denied("unexpected reply".into())),
    }
}

/// Review and decide at the gateway itself.
fn decide(desk: &Desk, row: &Row, choice: &Choice) -> TestResult<Row> {
    let local = Asker::Local(&DecidedBy::Local);
    let review = digest(desk, local, row, choice)?;
    decide_with(desk, local, row, choice, review).map_err(ctx("decide"))
}

fn is_changed<T>(result: Result<T, HostError>) -> bool {
    matches!(result, Err(HostError::Busy(text)) if text == CHANGED)
}

fn enrollment_for(byte: u8) -> TestResult<Enrollment> {
    let key = key(byte);
    let id = data_encoding::HEXLOWER.encode(&pin(byte));
    let short: String = id.chars().take(32).collect();
    Ok(Enrollment {
        label: "new phone".into(),
        node: node_id(&format!("phone-{short}"))?,
        public_key_hex: data_encoding::HEXLOWER.encode(&key),
    })
}

#[test]
fn the_window_follows_the_original_duration() {
    let at = 100 * DAY;
    // Thirty days give the longest window of three days.
    assert!(renewable(at - 3 * DAY, at, Some(30 * DAY)));
    assert!(!renewable(at - 3 * DAY - 1, at, Some(30 * DAY)));
    // Half a day gives a fifth of it, two hours at least one.
    assert!(renewable(at - 12 * HOUR / 5, at, Some(12 * HOUR)));
    assert!(!renewable(at - 12 * HOUR / 5 - 1, at, Some(12 * HOUR)));
    assert!(renewable(at - HOUR, at, Some(2 * HOUR)));
    assert!(!renewable(at - HOUR - 1, at, Some(2 * HOUR)));
    assert!(renewable(at - 3 * DAY, at, None));
    // An ended access is offered for thirty more days.
    assert!(renewable(at + 30 * DAY, at, Some(30 * DAY)));
    assert!(!renewable(at + 30 * DAY + 1, at, Some(30 * DAY)));
}

#[test]
fn one_request_survives_many_runs_and_restarts_and_renews_nothing() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 4, after(HOUR)?)?;
    let row = f.created()?;
    assert_eq!((row.kind, row.state), (Kind::Renewal, State::Open));
    assert_eq!(row.proposed, Term::Seconds(30 * 86_400));
    assert!(row.current_end.is_some() && !row.needs_membership);
    for _ in 0..3 {
        assert!(f.reopened(true)?.pass(&mut Pauses::new()));
        assert!(f.pass());
    }
    assert_eq!(f.open()?.len(), 1);
    assert_eq!(f.row(&row.id)?, row);
    assert_eq!(*lock(&f.assistants.calls), 0);
    assert_eq!(f.stored_grant("phone")?.revision.get(), 4);
    Ok(())
}

#[test]
fn distant_revoked_and_long_ended_grants_need_no_request() -> TestResult {
    let f = Fixture::new()?;
    for end in [after(20 * DAY)?, after(-31 * DAY)?, UNTIL_REVOKED] {
        f.grant("phone", 1, end)?;
        assert!(f.pass());
        assert!(f.open()?.is_empty());
    }
    f.grant("phone", 1, after(-DAY)?)?;
    f.revoke_grant("phone");
    assert!(f.pass());
    assert!(f.open()?.is_empty());
    Ok(())
}

#[test]
fn durations_follow_the_owner_and_stay_within_a_year() -> TestResult {
    let f = Fixture::new()?;
    let local = Asker::Local(&DecidedBy::Admin);
    let default = |term, revision| {
        f.desk.call(
            local,
            &Command::SetDefault {
                role: PermissionTier::Operator,
                term,
                revision,
            },
            &admitted,
        )
    };
    let Reply::Page(page) = default(Term::Seconds(7 * 86_400), 0).map_err(ctx("default"))? else {
        return Err(TestError::Missing("page"));
    };
    assert_eq!(page.revision, 1);
    assert!(page.owner && page.own_role == PermissionTier::Owner);
    assert!(
        page.defaults
            .contains(&(PermissionTier::Observer, Term::Seconds(30 * 86_400)))
    );
    assert!(is_changed(default(Term::UntilRevoked, 0)));
    assert_eq!(
        default_term(f.root.path(), PermissionTier::Operator).map_err(ctx("stored default"))?,
        Term::Seconds(7 * 86_400)
    );
    assert_eq!(
        i64::from(harw_protocol::device_access::MAX_TERM_SECS),
        MAX_TIMED_GRANT.as_secs()
    );

    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    assert_eq!(row.proposed, Term::Seconds(7 * 86_400));
    for seconds in [3599, 366 * 86_400 + 1] {
        assert!(review(&f.desk, local, &row, &approve(&row, Term::Seconds(seconds))).is_err());
    }
    let choice = approve(&row, Term::Seconds(366 * 86_400));
    let decided = decide(&f.desk, &row, &choice)?;
    let decision = some_or(decided.decision, "decision")?;
    assert_eq!(
        decision.end,
        Some(End::At(decision.at_unix + 366 * DAY))
    );
    Ok(())
}

#[test]
fn an_approval_is_recorded_once_and_applied_once_with_its_end() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 4, after(HOUR)?)?;
    let row = f.created()?;
    let boss = f.caller("boss", 1)?;
    let by = Asker::Device(&boss);
    let choice = approve(&row, Term::Seconds(30 * 86_400));
    let review = digest(&f.desk, by, &row, &choice)?;
    // The confirmation belongs to one duration.
    let other = approve(&row, Term::Seconds(86_400));
    assert!(is_changed(decide_with(&f.desk, by, &row, &other, review)));

    let first = decide_with(&f.desk, by, &row, &choice, review).map_err(ctx("decide"))?;
    assert_eq!(first.state, State::Applying);
    assert!(first.revision > row.revision);
    let again = decide_with(&f.desk, by, &row, &choice, review).map_err(ctx("repeat"))?;
    assert_eq!(again, first);
    for conflict in [&other, &Choice::Refuse] {
        assert!(is_changed(decide_with(
            &f.desk, by, &row, conflict, review
        )));
    }
    // A decision writes no permission itself.
    assert_eq!(*lock(&f.assistants.calls), 0);

    f.pass();
    f.pass();
    let done = f.row(&row.id)?;
    assert_eq!(done.state, State::Applied);
    assert_eq!(*lock(&f.assistants.calls), 1);
    let end = some_or(first.decision, "decision")?.end;
    assert_eq!(done.decision.and_then(|decision| decision.end), end);
    let grant = f.stored_grant("phone")?;
    assert_eq!(Some(end_of(grant.expires_at)), end);
    assert_eq!(grant.revision.get(), 5);
    let repeated = decide_with(&f.desk, by, &row, &choice, review).map_err(ctx("after"))?;
    assert_eq!(repeated.state, State::Applied);
    Ok(())
}

#[test]
fn a_crash_or_a_lost_answer_never_applies_a_decision_twice() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    let decided = decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    let end = some_or(decided.decision, "decision")?.end;
    // The process that recorded the decision is gone.
    let next = f.reopened(true)?;
    *lock(&f.assistants.lost) = true;
    next.pass(&mut Pauses::new());
    assert_eq!(f.row(&row.id)?.state, State::Applied);
    next.pass(&mut Pauses::new());
    assert_eq!(*lock(&f.assistants.calls), 1);
    let grant = f.stored_grant("phone")?;
    assert_eq!((grant.revision.get(), Some(end_of(grant.expires_at))), (2, end));

    // The grant was written, but its result was never recorded.
    f.grant("phone", 7, after(HOUR)?)?;
    let row = f.created()?;
    let decided = decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    let end = some_or(decided.decision.and_then(|decision| decision.end), "end")?;
    f.grant(
        "phone",
        8,
        Timestamp::from_second(some_or(unix(end), "timed end")?).map_err(ctx("end"))?,
    )?;
    f.pass();
    assert_eq!(f.row(&row.id)?.state, State::Applied);
    assert_eq!(*lock(&f.assistants.calls), 1);
    Ok(())
}

#[test]
fn a_device_never_decides_about_itself() -> TestResult {
    let f = Fixture::new()?;
    f.grant("boss", 1, after(HOUR)?)?;
    let row = f.created()?;
    // An owner device keeps its rights until revoked.
    assert_eq!(row.proposed, Term::UntilRevoked);
    let choice = Choice::Approve(Approval {
        term: Term::UntilRevoked,
        role: None,
        approvals: true,
        assistant: row.assistant.clone(),
    });
    let boss = f.caller("boss", 1)?;
    let by = Asker::Device(&boss);
    let review_digest = digest(&f.desk, by, &row, &choice)?;
    assert!(matches!(
        decide_with(&f.desk, by, &row, &choice, review_digest),
        Err(HostError::Denied(_))
    ));
    assert_eq!(f.row(&row.id)?.state, State::Open);
    let local = Asker::Local(&DecidedBy::Local);
    let timed = Choice::Approve(Approval {
        term: Term::Seconds(86_400),
        role: None,
        approvals: true,
        assistant: row.assistant.clone(),
    });
    assert!(review(&f.desk, local, &row, &timed).is_err());
    decide(&f.desk, &row, &choice)?;

    let phone = f.caller("phone", 2)?;
    for command in [
        Command::Decide {
            id: row.id.clone(),
            revision: row.revision,
            choice,
            review: review_digest,
        },
        Command::SetDefault {
            role: PermissionTier::Operator,
            term: Term::UntilRevoked,
            revision: 0,
        },
    ] {
        assert!(
            f.desk
                .call(Asker::Device(&phone), &command, &admitted)
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn every_change_after_the_review_makes_it_stale() -> TestResult {
    type Change = fn(&Fixture) -> TestResult;
    let changes: [(&str, Change); 6] = [
        ("new grant", |f| f.grant("phone", 5, after(HOUR)?)),
        ("revoked grant", |f| {
            f.revoke_grant("phone");
            Ok(())
        }),
        ("role", |f| {
            f.devices()
                .set_tier(&device_id("phone")?, PermissionTier::Observer)
                .map(drop)
                .map_err(ctx("change role"))
        }),
        ("role end", |f| {
            f.devices()
                .set_role_end(&device_id("phone")?, Some(unix_now() + 90 * DAY))
                .map_err(ctx("change role end"))
        }),
        ("key", |f| {
            let mut pins = String::new();
            for (name, byte, ..) in DEVICES {
                let byte = if name == "phone" { 8 } else { byte };
                pins.push_str(&pin_line(&format!("{name}-node"), &key(byte)));
            }
            write(&f.root.path().join(PEERS_FILE), pins.as_bytes())
        }),
        ("revoked device", |f| {
            f.devices()
                .mark_revoked(&device_id("phone")?)
                .map(drop)
                .map_err(ctx("revoke device"))
        }),
    ];
    for (name, change) in changes {
        let f = Fixture::new()?;
        f.grant("phone", 4, after(HOUR)?)?;
        let row = f.created()?;
        let choice = approve(&row, Term::Seconds(86_400));
        let local = Asker::Local(&DecidedBy::Local);
        let review = digest(&f.desk, local, &row, &choice)?;
        change(&f)?;
        assert!(
            is_changed(decide_with(&f.desk, local, &row, &choice, review)),
            "{name}"
        );
        f.pass();
        assert_eq!(f.row(&row.id)?.state, State::Superseded, "{name}");
        assert_eq!(*lock(&f.assistants.calls), 0, "{name}");
    }
    Ok(())
}

#[test]
fn a_change_after_the_decision_ends_it_without_an_effect() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 4, after(HOUR)?)?;
    let row = f.created()?;
    decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    f.revoke_grant("phone");
    f.pass();
    let failed = f.row(&row.id)?;
    assert_eq!(failed.state, State::Failed);
    assert_eq!(
        failed.decision.and_then(|decision| decision.failure),
        Some(FailureCode::Revoked)
    );
    assert_eq!(*lock(&f.assistants.calls), 0);
    Ok(())
}

#[test]
fn a_withdrawn_approval_permission_ends_an_approved_change() -> TestResult {
    let f = Fixture::new()?;
    f.grant("boss", 1, after(HOUR)?)?;
    let row = f.created()?;
    let choice = Choice::Approve(Approval {
        term: Term::UntilRevoked,
        role: None,
        approvals: true,
        assistant: row.assistant.clone(),
    });
    decide(&f.desk, &row, &choice)?;
    let devices = f.devices();
    let text = std::fs::read_to_string(devices.path()).map_err(ctx("read devices"))?;
    assert_eq!(text.matches("|approve").count(), 1);
    write(devices.path(), text.replace("|approve", "").as_bytes())?;
    f.pass();
    let failed = f.row(&row.id)?;
    assert_eq!(failed.state, State::Failed);
    assert_eq!(
        failed.decision.and_then(|decision| decision.failure),
        Some(FailureCode::SubjectChanged)
    );
    assert_eq!(*lock(&f.assistants.calls), 0);
    Ok(())
}

#[test]
fn a_busy_lock_only_delays_an_approved_change() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    *lock(&f.assistants.busy) = true;
    let mut pauses = Pauses::new();
    f.desk.pass(&mut pauses);
    f.desk.pass(&mut pauses);
    // The second pass respects the pause of the first one.
    assert_eq!(*lock(&f.assistants.calls), 1);
    assert_eq!(f.row(&row.id)?.state, State::Applying);

    // A held policy lock reads like a revocation, but it proves nothing.
    let held = f
        .devices()
        .lock_policy_for_write()
        .map_err(ctx("hold policy lock"))?;
    f.pass();
    drop(held);
    assert_eq!(f.row(&row.id)?.state, State::Applying);

    *lock(&f.assistants.busy) = false;
    f.pass();
    assert_eq!(f.row(&row.id)?.state, State::Applied);
    Ok(())
}

#[test]
fn an_approval_for_a_gone_assistant_ends_but_an_unreadable_one_waits() -> TestResult {
    let released = PersonalUiaState::Released {
        recipient: ContentDigest::of(b"recipient"),
        checkpoint: ContentDigest::of(b"checkpoint"),
        released_at: NonZeroU64::MIN,
    };
    assert!(is_gone(&released) && is_gone(&PersonalUiaState::Retired));
    // A paused assistant can return.
    assert!(!is_gone(&PersonalUiaState::Paused) && !is_gone(&PersonalUiaState::Active));

    let f = Fixture::new()?;
    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    decide(&f.desk, &row, &approve(&row, Term::UntilRevoked))?;
    *lock(&f.assistants.hidden) = true;
    f.pass();
    assert_eq!(f.row(&row.id)?.state, State::Applying);

    *lock(&f.assistants.gone) = true;
    f.pass();
    let failed = f.row(&row.id)?;
    assert_eq!(failed.state, State::Failed);
    assert_eq!(
        failed.decision.and_then(|decision| decision.failure),
        Some(FailureCode::SubjectChanged)
    );
    assert!(f.open()?.is_empty());
    assert_eq!(*lock(&f.assistants.calls), 0);
    Ok(())
}

#[test]
fn an_approval_whose_end_has_passed_lapses_without_an_effect() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    f.desk
        .ledger
        .update(|book| {
            book.change(&row.id, |stored| {
                if let Some(decision) = &mut stored.row.decision {
                    decision.end = Some(End::At(unix_now() - 1));
                }
            })
        })
        .map_err(ctx("move the end"))?;
    f.pass();
    assert_eq!(f.row(&row.id)?.state, State::Lapsed);
    assert_eq!(*lock(&f.assistants.calls), 0);
    Ok(())
}

fn ask(
    f: &Fixture,
    caller: &Caller,
    permissions: &[AssistantCapability],
) -> Result<Row, HostError> {
    let ask = Command::Ask(Ask::Assistant {
        instance: None,
        permissions: wire_order(permissions),
    });
    match f.desk.call(Asker::Device(caller), &ask, &admitted)? {
        Reply::Row { row, .. } => Ok(row),
        _ => Err(HostError::Denied("unexpected reply".into())),
    }
}

#[test]
fn asking_is_limited_and_quiet_after_a_refusal() -> TestResult {
    let f = Fixture::new()?;
    let phone = f.caller("phone", 2)?;
    let row = ask(&f, &phone, CHAT).map_err(ctx("first request"))?;
    assert_eq!((row.kind, row.state), (Kind::Access, State::Open));
    assert_eq!(row.subject.device.as_str(), "phone");
    // The same or a smaller wish is the same request.
    assert_eq!(ask(&f, &phone, CHAT).map_err(ctx("again"))?, row);
    assert_eq!(ask(&f, &phone, READ).map_err(ctx("less"))?, row);
    let more = [CHAT, &[AssistantCapability::ObserveActivity]].concat();
    assert!(matches!(
        ask(&f, &phone, &more),
        Err(HostError::Busy(_))
    ));

    decide(&f.desk, &row, &Choice::Refuse)?;
    assert_eq!(f.row(&row.id)?.state, State::Refused);
    assert!(matches!(ask(&f, &phone, CHAT), Err(HostError::Denied(_))));

    let limited = Fixture::new()?;
    for _ in 0..ASKS_PER_DAY {
        let row = ask(&limited, &phone, CHAT).map_err(ctx("allowed request"))?;
        limited
            .desk
            .ledger
            .update(|book| book.change(&row.id, |stored| stored.row.state = State::Superseded))
            .map_err(ctx("close request"))?;
    }
    assert!(matches!(
        ask(&limited, &phone, CHAT),
        Err(HostError::Denied(_))
    ));
    Ok(())
}

#[test]
fn owner_rights_never_reach_another_device() -> TestResult {
    let f = Fixture::new()?;
    let phone = f.caller("phone", 2)?;
    for right in [
        AssistantCapability::Configure,
        AssistantCapability::ManageLifecycle,
        AssistantCapability::ManageDevices,
    ] {
        let wanted = [CHAT, &[right]].concat();
        assert!(matches!(
            ask(&f, &phone, &wanted),
            Err(HostError::Denied(_))
        ));
    }
    // The device was an owner device when it received these rights.
    f.grant("phone", 1, after(HOUR)?)?;
    if let Some((state, _)) = lock(&f.assistants.grants).get_mut("phone") {
        state.capabilities.push(AssistantCapability::Configure);
    }
    let row = f.created()?;
    let mut shown = some_or(row.assistant.clone(), "assistant")?;
    assert_eq!(shown.permissions, CHAT);
    shown.permissions = wire_order(&[CHAT, &[AssistantCapability::Configure]].concat());
    let choice = Choice::Approve(Approval {
        term: Term::UntilRevoked,
        role: None,
        approvals: false,
        assistant: Some(shown),
    });
    let local = Asker::Local(&DecidedBy::Local);
    assert!(review(&f.desk, local, &row, &choice).is_err());
    Ok(())
}

#[test]
fn a_device_sees_only_its_own_requests() -> TestResult {
    let f = Fixture::new()?;
    let (phone, tablet) = (f.caller("phone", 2)?, f.caller("tablet", 3)?);
    let row = ask(&f, &phone, READ).map_err(ctx("request"))?;
    let get = Command::Get { id: row.id.clone() };
    let list = Command::List {
        after: None,
        limit: 20,
    };
    assert!(matches!(
        f.desk.call(Asker::Device(&tablet), &get, &admitted),
        Err(HostError::NotFound)
    ));
    let rows = |caller: &Caller| match f.desk.call(Asker::Device(caller), &list, &admitted) {
        Ok(Reply::Page(page)) => Ok(page.rows.len()),
        Ok(_) => Err(TestError::Missing("page")),
        Err(error) => Err(ctx("page")(error)),
    };
    assert_eq!(rows(&tablet)?, 0);
    assert_eq!(rows(&phone)?, 1);
    assert_eq!(rows(&f.caller("boss", 1)?)?, 1);
    Ok(())
}

#[test]
fn a_device_without_membership_joins_the_same_owner_only_by_approval() -> TestResult {
    let f = Fixture::new()?;
    let tablet = f.caller("tablet", 3)?;
    let row = ask(&f, &tablet, READ).map_err(ctx("request"))?;
    assert!(row.needs_membership);
    assert!(f.member("tablet").is_err());
    decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    assert!(f.member("tablet").is_err());
    f.pass();
    assert_eq!(f.row(&row.id)?.state, State::Applied);
    assert_eq!(f.member("tablet")?.user_id, USER);
    assert_eq!(f.stored_grant("tablet")?.capabilities, READ);
    Ok(())
}

#[test]
fn an_ended_role_and_its_assistant_share_one_request() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 3, after(HOUR)?)?;
    let renewal = f.created()?;
    assert_eq!(renewal.kind, Kind::Renewal);
    // Both ended while nobody decided.
    f.grant("phone", 3, after(-HOUR)?)?;
    let phone = device_id("phone")?;
    f.devices()
        .set_role_end(&phone, Some(unix_now() - HOUR))
        .map_err(ctx("end role"))?;
    f.pass();
    assert_eq!(f.row(&renewal.id)?.state, State::Superseded);
    let row = f.created()?;
    assert_eq!(row.kind, Kind::Role);
    assert_eq!(row.requested_role, Some(PermissionTier::Operator));
    assert!(row.assistant.is_some());

    decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    // The gateway stops between the role and the permission.
    *lock(&f.assistants.busy) = true;
    f.pass();
    assert_eq!(*lock(&f.effects.calls), 1);
    let open = f.open()?;
    assert!(
        open.iter()
            .all(|stored| stored.role_done && stored.row.state == State::Applying)
    );
    assert!(take_applying(f.root.path()).map_err(ctx("recovery"))?.is_empty());
    *lock(&f.assistants.busy) = false;
    f.reopened(true)?.pass(&mut Pauses::new());
    let done = f.row(&row.id)?;
    assert_eq!(done.state, State::Applied);
    assert_eq!(*lock(&f.effects.calls), 1);
    let end = some_or(done.decision.and_then(|decision| decision.end), "end")?;
    assert_eq!(
        f.devices().role_end(&phone).map_err(ctx("role end"))?,
        unix(end)
    );
    assert_eq!(end_of(f.stored_grant("phone")?.expires_at), end);
    Ok(())
}

/// The role and the grant of the phone end soon, and both have a request.
fn both_ending(f: &Fixture) -> TestResult<(Row, Row)> {
    f.grant("phone", 3, after(HOUR)?)?;
    f.devices()
        .set_role_end(&device_id("phone")?, Some(unix_now() + HOUR))
        .map_err(ctx("role end"))?;
    f.pass();
    let mut open = f.open()?.into_iter().map(|stored| stored.row);
    let role = some_or(open.next(), "role request")?;
    let renewal = some_or(open.next(), "renewal request")?;
    assert!(open.next().is_none());
    assert_eq!((role.kind, role.assistant.is_none()), (Kind::Role, true));
    assert_eq!(renewal.kind, Kind::Renewal);
    Ok((role, renewal))
}

/// Let time pass until both have ended. The requests keep the same ends.
fn both_ended(f: &Fixture) -> TestResult {
    let ended = unix_now() - HOUR;
    let expires_at = Timestamp::from_second(ended).map_err(ctx("ended grant"))?;
    f.grant("phone", 3, expires_at)?;
    f.devices()
        .set_role_end(&device_id("phone")?, Some(ended))
        .map_err(ctx("end role"))?;
    f.desk
        .ledger
        .update(|book| {
            for stored in book.open.iter_mut().chain(&mut book.decided) {
                stored.role_end = Some(End::At(ended));
                if let Some(grant) = &mut stored.grant {
                    grant.expires_at = Some(expires_at);
                }
            }
            Ok(())
        })
        .map_err(ctx("move the ends"))
}

#[test]
fn requests_from_before_the_end_become_one_after_it() -> TestResult {
    let f = Fixture::new()?;
    let (role, renewal) = both_ending(&f)?;
    f.pass();
    assert_eq!(f.open()?.len(), 2);
    both_ended(&f)?;
    let combined = f.created()?;
    assert_eq!(combined.kind, Kind::Role);
    assert_eq!(combined.requested_role, Some(PermissionTier::Operator));
    assert_eq!(
        combined
            .assistant
            .as_ref()
            .map(|shown| shown.permissions.as_slice()),
        Some(CHAT)
    );
    for id in [&role.id, &renewal.id] {
        assert_eq!(f.row(id)?.state, State::Superseded);
    }
    let book = f.desk.ledger.load().map_err(ctx("list"))?;
    for _ in 0..3 {
        assert!(f.reopened(true)?.pass(&mut Pauses::new()));
    }
    assert!(f.desk.ledger.load().map_err(ctx("list again"))? == book);
    Ok(())
}

#[test]
fn an_answered_or_own_role_request_is_never_replaced() -> TestResult {
    // Refused by the owner.
    let f = Fixture::new()?;
    let (role, renewal) = both_ending(&f)?;
    decide(&f.desk, &role, &Choice::Refuse)?;
    both_ended(&f)?;
    assert_eq!(f.created()?.id, renewal.id);
    assert_eq!(f.row(&role.id)?.state, State::Refused);

    // Asked for by the device itself.
    let f = Fixture::new()?;
    let (role, renewal) = both_ending(&f)?;
    f.desk
        .ledger
        .update(|book| book.change(&role.id, |stored| stored.asked = true))
        .map_err(ctx("own request"))?;
    both_ended(&f)?;
    f.pass();
    for id in [&role.id, &renewal.id] {
        assert_eq!(f.row(id)?.state, State::Open);
    }
    assert_eq!(f.open()?.len(), 2);
    Ok(())
}

#[test]
fn a_refused_request_is_not_repeated_for_the_same_grant() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 3, after(HOUR)?)?;
    let row = f.created()?;
    decide(&f.desk, &row, &Choice::Refuse)?;
    f.pass();
    f.reopened(true)?.pass(&mut Pauses::new());
    assert!(f.open()?.is_empty());
    // A later grant gets its own request.
    f.grant("phone", 4, after(HOUR)?)?;
    assert_ne!(f.created()?.id, row.id);
    Ok(())
}

fn permanent(f: &Fixture, role: PermissionTier, revision: u64) -> TestResult<Permanent> {
    let member = f.member("phone")?;
    Ok(Permanent {
        device: member.device,
        key_fingerprint: member.key_fingerprint,
        instance: f.assistants.record.instance.clone(),
        role,
        grant_revision: some_or(NonZeroU64::new(revision), "revision")?,
    })
}

#[test]
fn a_permanent_approval_counts_only_for_its_role_and_grant() -> TestResult {
    let f = Fixture::new()?;
    let (remote, phone) = (f.root.path(), device_id("phone")?);
    let instance = &f.assistants.record.instance;
    let current = |revision: u64, end| -> TestResult<Result<(), HostError>> {
        let revision = some_or(NonZeroU64::new(revision), "revision")?;
        let member = f.member("phone")?;
        Ok(permanent_access_current(
            remote, &member, instance, revision, end,
        ))
    };
    let set = |tier| {
        f.devices()
            .set_tier(&phone, tier)
            .map(drop)
            .map_err(ctx("change role"))
    };
    assert_eq!(current(1, UNTIL_REVOKED)?, Err(HostError::Revoked));
    assert_eq!(current(1, after(HOUR)?)?, Ok(()));
    let approval = permanent(&f, PermissionTier::Operator, 5)?;
    approve_permanent(remote, approval.clone()).map_err(ctx("approve"))?;
    assert_eq!(current(5, UNTIL_REVOKED)?, Ok(()));
    // An older dormant grant with other rights stays dormant.
    assert_eq!(current(4, UNTIL_REVOKED)?, Err(HostError::Revoked));

    for tier in [PermissionTier::Observer, PermissionTier::Maintainer] {
        set(tier)?;
        assert_eq!(current(5, UNTIL_REVOKED)?, Err(HostError::Revoked));
    }
    set(PermissionTier::Operator)?;
    assert_eq!(current(5, UNTIL_REVOKED)?, Ok(()));

    // An owner grant removes the approval before it is written.
    set(PermissionTier::Owner)?;
    assert_eq!(current(9, UNTIL_REVOKED)?, Ok(()));
    forget_permanent(remote, &phone, instance, None).map_err(ctx("forget"))?;
    set(PermissionTier::Operator)?;
    assert_eq!(current(5, UNTIL_REVOKED)?, Err(HostError::Revoked));

    approve_permanent(remote, approval.clone()).map_err(ctx("approve again"))?;
    let next = permanent(&f, PermissionTier::Operator, 6)?;
    approve_permanent(remote, next.clone()).map_err(ctx("approve next"))?;
    forget_permanent(remote, &phone, instance, Some(next.grant_revision))
        .map_err(ctx("keep next"))?;
    assert!(permanent_approved(remote, &next).map_err(ctx("next"))?);
    assert!(!permanent_approved(remote, &approval).map_err(ctx("old"))?);
    assert!(approve_permanent(remote, permanent(&f, PermissionTier::Owner, 7)?).is_err());
    Ok(())
}

#[test]
fn a_damaged_list_is_reported_and_never_replaced() -> TestResult {
    let f = Fixture::new()?;
    let path = f.root.path().join("device-access-v1.json");
    // Forgetting nothing creates no list.
    forget_permanent(
        f.root.path(),
        &device_id("phone")?,
        &f.assistants.record.instance,
        None,
    )
    .map_err(ctx("nothing to forget"))?;
    assert!(!path.exists());

    write(&path, b"{\"version\":1")?;
    let phone = f.caller("phone", 2)?;
    assert!(matches!(ask(&f, &phone, READ), Err(HostError::Denied(_))));
    assert!(f.pass());
    // A refusal before the write must not look like an uncertain one.
    assert!(matches!(
        f.desk.ledger.update(|_| Ok(())),
        Err(HostError::Denied(_))
    ));
    let member = f.member("phone")?;
    let instance = &f.assistants.record.instance;
    let current = |end| {
        permanent_access_current(f.root.path(), &member, instance, NonZeroU64::MIN, end)
    };
    assert!(matches!(
        current(UNTIL_REVOKED),
        Err(HostError::Storage(_))
    ));
    // Existing timed access does not depend on the list.
    assert_eq!(current(after(HOUR)?), Ok(()));
    assert_eq!(
        std::fs::read(&path).map_err(ctx("read list"))?,
        b"{\"version\":1"
    );

    std::fs::remove_file(&path).map_err(ctx("remove list"))?;
    let target = f.root.path().join("elsewhere");
    write(&target, b"")?;
    std::os::unix::fs::symlink(&target, &path).map_err(ctx("link"))?;
    assert!(f.desk.ledger.load().is_err());
    Ok(())
}

#[test]
fn a_held_policy_lock_refuses_a_decision_without_a_write() -> TestResult {
    let f = Fixture::new()?;
    let boss = f.caller("boss", 1)?;
    let held = f
        .devices()
        .lock_policy_for_write()
        .map_err(ctx("hold policy lock"))?;
    for asker in [Asker::Local(&DecidedBy::Local), Asker::Device(&boss)] {
        assert!(matches!(
            f.desk.admit(asker, None, None),
            Err(HostError::Busy(_))
        ));
    }
    drop(held);
    f.desk
        .admit(Asker::Device(&boss), None, Some(USER))
        .map_err(ctx("current owner"))?;
    assert!(matches!(
        f.desk.admit(Asker::Device(&boss), None, Some("u_other")),
        Err(HostError::Denied(_))
    ));
    let phone = f.caller("phone", 2)?;
    assert!(f.desk.admit(Asker::Device(&phone), None, None).is_err());
    Ok(())
}

#[test]
fn a_new_device_is_added_only_by_its_own_key_and_an_approval() -> TestResult {
    let f = Fixture::new()?;
    let local = Asker::Local(&DecidedBy::Admin);
    let enrollment = enrollment_for(7)?;
    let propose = |desk: &Desk, enrollment: &Enrollment| {
        match desk.call(local, &Command::Propose(enrollment.clone()), &admitted) {
            Ok(Reply::Row { row, .. }) => Ok(row),
            Ok(_) => Err(HostError::Denied("unexpected reply".into())),
            Err(error) => Err(error),
        }
    };
    let mut foreign = enrollment.clone();
    foreign.node = enrollment_for(8)?.node;
    assert!(propose(&f.desk, &foreign).is_err());
    // Without a running gateway nobody could add the device.
    let alone = f.reopened(false)?;
    assert!(propose(&alone, &enrollment).is_err());

    let row = propose(&f.desk, &enrollment).map_err(ctx("propose"))?;
    assert_eq!(row.kind, Kind::Join);
    lock(&f.effects.waiting).push(enrollment.clone());
    assert_eq!(f.created()?, row);
    let choice = Choice::Approve(Approval {
        term: Term::Seconds(86_400),
        role: Some(PermissionTier::Operator),
        approvals: false,
        assistant: None,
    });
    let owner = Choice::Approve(Approval {
        term: Term::UntilRevoked,
        role: Some(PermissionTier::Owner),
        approvals: true,
        assistant: None,
    });
    assert!(review(&f.desk, local, &row, &owner).is_err());

    *lock(&f.effects.restart) = true;
    let decided = decide(&f.desk, &row, &choice)?;
    f.pass();
    let waiting = f.row(&row.id)?;
    assert_eq!(waiting.state, State::Applying);
    assert_eq!(
        waiting.decision.and_then(|decision| decision.failure),
        Some(FailureCode::RestartRequired)
    );
    let recovered = take_applying(f.root.path()).map_err(ctx("recovery"))?;
    assert_eq!(recovered.len(), 1);
    assert!(
        super::enrollment(f.root.path(), &row.id).map_err(ctx("enrollment"))?
            == Some(enrollment.clone())
    );

    *lock(&f.effects.restart) = false;
    f.pass();
    let done = f.row(&row.id)?;
    assert_eq!(done.state, State::Applied);
    assert_eq!(
        done.decision.as_ref().and_then(|decision| decision.end),
        decided.decision.and_then(|decision| decision.end)
    );
    assert!(
        super::enrollment(f.root.path(), &row.id)
            .map_err(ctx("closed enrollment"))?
            .is_none()
    );
    let Reply::Row { profile, .. } = f
        .desk
        .call(local, &Command::Get { id: row.id }, &admitted)
        .map_err(ctx("get"))?
    else {
        return Err(TestError::Missing("row"));
    };
    assert_eq!(profile.as_deref(), Some("HARW:PROFILE"));
    // The device is known now, so its waiting entry creates nothing.
    f.pass();
    assert!(f.open()?.is_empty());
    assert!(propose(&f.desk, &enrollment).is_err());
    Ok(())
}

#[test]
fn a_recovered_result_is_recorded_once_with_the_decided_end() -> TestResult {
    let f = Fixture::new()?;
    let phone = device_id("phone")?;
    f.devices()
        .set_role_end(&phone, Some(unix_now() + HOUR))
        .map_err(ctx("role end"))?;
    let row = f.created()?;
    assert_eq!((row.kind, row.assistant.is_none()), (Kind::Role, true));
    let remote = f.root.path();
    let result = |result| finish(remote, &row.id, result);
    assert!(is_changed(result(Ok(End::UntilRevoked))));
    let decided = decide(&f.desk, &row, &approve(&row, Term::Seconds(86_400)))?;
    let end = some_or(decided.decision.and_then(|decision| decision.end), "end")?;
    assert!(is_changed(result(Ok(End::UntilRevoked))));
    result(Err(FailureCode::RestartRequired)).map_err(ctx("restart"))?;
    assert_eq!(f.row(&row.id)?.state, State::Applying);
    result(Ok(end)).map_err(ctx("finish"))?;
    let done = f.row(&row.id)?;
    assert_eq!(done.state, State::Applied);
    result(Ok(end)).map_err(ctx("finish again"))?;
    assert_eq!(f.row(&row.id)?, done);
    assert!(is_changed(result(Err(FailureCode::Internal))));
    let unknown = new_id().map_err(ctx("ID"))?;
    assert!(matches!(
        finish(remote, &unknown, Ok(end)),
        Err(HostError::NotFound)
    ));
    Ok(())
}

#[test]
fn only_one_process_applies_decisions() -> TestResult {
    let f = Fixture::new()?;
    let remote = f.root.path();
    assert!(!worker_running(remote).map_err(ctx("no gateway"))?);
    let first = take_worker_lock(remote).map_err(ctx("first worker"))?;
    assert!(first.is_some());
    assert!(
        take_worker_lock(remote)
            .map_err(ctx("second worker"))?
            .is_none()
    );
    assert!(worker_running(remote).map_err(ctx("gateway"))?);
    drop(first);
    assert!(!worker_running(remote).map_err(ctx("stopped gateway"))?);
    Ok(())
}

#[tokio::test]
async fn the_worker_applies_a_decision_of_another_process_within_seconds() -> TestResult {
    let f = Fixture::new()?;
    f.grant("phone", 1, after(HOUR)?)?;
    let row = f.created()?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let worker = Worker::new(Arc::clone(&f.desk)).spawn(stopped);
    let elsewhere = f.reopened(false)?;
    decide(&elsewhere, &row, &approve(&row, Term::Seconds(86_400)))?;
    let applied = tokio::time::timeout(Duration::from_secs(30), async {
        while f.row(&row.id)?.state != State::Applied {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<(), TestError>(())
    })
    .await
    .map_err(ctx("worker"))?;
    applied?;
    assert_eq!(*lock(&f.assistants.calls), 1);
    stop.send(true).map_err(ctx("stop worker"))?;
    worker.await.map_err(ctx("worker end"))?;
    assert!(!worker_running(f.root.path()).map_err(ctx("lock released"))?);
    Ok(())
}
