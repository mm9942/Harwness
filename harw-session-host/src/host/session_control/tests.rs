use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_protocol::approvals::ApprovalKind;
use harw_protocol::session_wire::{
    CreateParams, HelloParams, PageParams, ProjectsParams, SESSION_WIRE_MINOR,
};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
};
use harw_protocol::{ApprovalRequest, SessionPort as _};
use harw_types::{
    ApprovalId, DeviceId, NodeId, PermissionTier, ReviewDecision, RiskLevel, TenantId, TurnId,
    WorkId,
};
use tokio::sync::Notify;

use super::*;
use crate::approvals::{ApprovalBackend as _, MemoryApprovals};
use crate::driver::{
    CancelSignal, DriverFuture, EventSink, ExecutionAdmission, Setting, TurnDriver,
};
use crate::host::{HostConfig, HostConnection};
use crate::identity::test_identity::scoped;
use crate::identity::{ClientIdentity, gateway_caps_for_tier};
use crate::index::{
    ProfileIndex, ProfilePage, ProfileRow, ProfileShare, ProjectPage, ResolvedProject, ShareMode,
    ShareSettings,
};
use crate::record::HostedSessionRecord;
use crate::replay::MemoryTranscripts;
use crate::tool_host::ToolHost;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Records every turn. A held turn ends when it is cancelled or released.
#[derive(Default)]
struct Driver {
    turns: Mutex<Vec<TurnInput>>,
    hold: AtomicBool,
    release: Notify,
    park: AtomicBool,
}

impl TurnDriver for Driver {
    fn prepare_execution(&self, _: &SessionId, _: ExecutionAdmission) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn run_turn(
        &self,
        input: TurnInput,
        mut cancel: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async move {
            if let Ok(mut turns) = self.turns.lock() {
                turns.push(input);
            }
            if self.park.load(Ordering::SeqCst) {
                return Ok(TurnOutcome::AwaitingApproval);
            }
            if self.hold.load(Ordering::SeqCst) {
                tokio::select! {
                    () = self.release.notified() => {}
                    _ = cancel.changed() => return Ok(TurnOutcome::Interrupted),
                }
            }
            Ok(TurnOutcome::Completed)
        })
    }

    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        Box::pin(async { Ok(TurnOutcome::Completed) })
    }

    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

/// Only names the folder in which chats are bound to parts.
struct Folder(PathBuf);

impl ProfileIndex for Folder {
    fn sessions_root(&self) -> &Path {
        &self.0
    }
    fn projects(&self, _: &ProjectsParams) -> Result<ProjectPage, HostError> {
        Ok(ProjectPage {
            projects: Vec::new(),
            next_cursor: None,
        })
    }
    fn page(&self, _: &PageParams) -> Result<ProfilePage, HostError> {
        Ok(ProfilePage {
            rows: Vec::new(),
            next_cursor: None,
        })
    }
    fn row(&self, _: &SessionId) -> Result<Option<ProfileRow>, HostError> {
        Ok(None)
    }
    fn newest(&self, _: usize) -> Result<Vec<ProfileRow>, HostError> {
        Ok(Vec::new())
    }
    fn resolve_project(&self, _: &str) -> Result<Option<ResolvedProject>, HostError> {
        Ok(None)
    }
    fn workdir(&self, _: &SessionId) -> Result<Option<PathBuf>, HostError> {
        Ok(None)
    }
}

struct Fixture {
    state: tempfile::TempDir,
    profile: tempfile::TempDir,
    host: SessionHost,
    driver: Arc<Driver>,
    approvals: Arc<MemoryApprovals>,
    connection: HostConnection,
    instance: AssistantInstanceRef,
    member: VerifiedUserMembership,
}

const LATER: SignedDuration = SignedDuration::from_secs(60);

impl Fixture {
    async fn new() -> TestResult<Self> {
        let state = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let tenant = TenantId::try_from_str("tenant-a")?;
        let node = NodeId::try_from_str("phone-node")?;
        let member = VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: tenant.clone(),
            device: DeviceId::try_from_str("phone")?,
            node: node.clone(),
            key_fingerprint: [7; 32],
            issued_revision: 1,
        };
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [8; 32],
                    tenant: tenant.clone(),
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse("assistant-1")?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [8; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let driver = Arc::new(Driver::default());
        let approvals = Arc::new(MemoryApprovals::new());
        let host = SessionHost::open_with_profile(
            HostConfig::new(state.path().to_path_buf()),
            Arc::clone(&driver) as Arc<dyn TurnDriver>,
            Arc::new(MemoryTranscripts::new()),
            Arc::clone(&approvals) as Arc<dyn crate::approvals::ApprovalBackend>,
            ToolHost::disabled(),
            ProfileShare {
                settings: ShareSettings {
                    mode: ShareMode::Continue,
                    tenant: tenant.clone(),
                    legacy_rows: 10,
                    listener_tier: PermissionTier::Owner,
                },
                index: Arc::new(Folder(profile.path().to_path_buf())),
            },
        )?;
        let connection = host.connect(identity(&member))?;
        connection
            .hello(HelloParams {
                client_label: "session control test".into(),
                wire_minor: SESSION_WIRE_MINOR,
                features: Vec::new(),
                requested_caps: None,
            })
            .await?;
        Ok(Self {
            state,
            profile,
            host,
            driver,
            approvals,
            connection,
            instance,
            member,
        })
    }

    async fn chat(&self) -> TestResult<SessionId> {
        Ok(self
            .connection
            .create(CreateParams::default())
            .await?
            .session_id)
    }

    fn revision(&self, id: &SessionId) -> TestResult<u64> {
        let slot = self.host.inner.slot(id)?;
        let updated_at = slot.lock()?.record.updated_at;
        Ok(session_revision(updated_at))
    }

    /// Changes the record of a loaded chat without moving its revision.
    fn edit(&self, id: &SessionId, edit: impl FnOnce(&mut HostedSessionRecord)) -> TestResult {
        let slot = self.host.inner.slot(id)?;
        edit(&mut slot.lock()?.record);
        Ok(())
    }

    fn request<'a>(
        &'a self,
        request_id: &'a str,
        session: &'a SessionId,
        change: ControlChange<'a>,
    ) -> TestResult<ControlRequest<'a>> {
        Ok(ControlRequest {
            instance: &self.instance,
            member: &self.member,
            request_id,
            session,
            expected: self.revision(session).unwrap_or(1),
            change,
            valid_until: Timestamp::now().checked_add(LATER)?,
        })
    }

    fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
        self.host.session_controller().apply(request)
    }

    fn turns(&self) -> usize {
        self.driver.turns.lock().map_or(0, |turns| turns.len())
    }

    async fn until(&self, id: &SessionId, done: impl Fn(&SlotState) -> bool) -> TestResult {
        for _ in 0..400 {
            if done(&*self.host.inner.slot(id)?.lock()?) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Err("the chat never got there".into())
    }

    fn receipts(&self) -> PathBuf {
        self.state.path().join("session-control")
    }

    fn only_receipt(&self) -> TestResult<PathBuf> {
        let mut entries = std::fs::read_dir(self.receipts())?;
        let first = entries.next().ok_or("no receipt")??.path();
        assert!(entries.next().is_none());
        Ok(first)
    }
}

fn identity(member: &VerifiedUserMembership) -> ClientIdentity {
    let mut identity = scoped(1, PermissionTier::Owner, &member.tenant);
    identity.caps = identity
        .caps
        .with(gateway_caps_for_tier(PermissionTier::Owner));
    identity.device = Some(member.device.clone());
    identity.authenticated_node = Some(member.node.clone());
    identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
    identity
}

fn idle(state: &SlotState) -> bool {
    !state.arbiter.is_running() && state.arbiter.depth() == 0 && !state.parked
}

fn receipt(outcome: ControlOutcome) -> TestResult<(ControlState, bool)> {
    match outcome {
        ControlOutcome::Receipt(receipt) => Ok((receipt.state, receipt.replay)),
        ControlOutcome::Conflict { .. } => Err("expected a receipt".into()),
    }
}

fn approval() -> ApprovalRequest {
    let now = Timestamp::now();
    ApprovalRequest {
        id: ApprovalId::new(),
        work_id: WorkId::new(),
        kind: ApprovalKind::Exec {
            turn_id: TurnId::new(),
            command: vec!["true".into()],
            cwd: "/".into(),
            reasoning: None,
        },
        summary: "run true".into(),
        risk: RiskLevel::Low,
        requested_at: now,
        timeout_at: ApprovalRequest::default_timeout_at(now),
        decisions: vec![ReviewDecision::Approved, ReviewDecision::Rejected],
    }
}

const WATER: ControlChange<'_> = ControlChange::Steer {
    text: "water the beds",
};

#[tokio::test]
async fn an_instruction_runs_once_with_the_authority_of_the_creator() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    let request = fx.request("r1", &id, WATER)?;
    assert_eq!(
        receipt(fx.apply(&request)?)?,
        (ControlState::Accepted, false)
    );
    assert_ne!(fx.revision(&id)?, request.expected);
    fx.until(&id, |state| idle(state) && fx.turns() == 1)
        .await?;
    {
        let turns = fx.driver.turns.lock().map_err(|_| "poisoned")?;
        let [turn] = turns.as_slice() else {
            return Err("expected one turn".into());
        };
        assert_eq!(turn.text, "[harw-assistant] water the beds");
        assert_eq!(turn.submitted_by, "assistant");
        assert_eq!(turn.actor, identity(&fx.member).actor);
        assert!(!turn.title_seed_human);
    }
    let text = std::fs::read_to_string(fx.only_receipt()?)?;
    assert!(!text.contains("water"));

    // The stored answer comes first, whatever else would refuse the request.
    fx.host.drain(1000);
    let late = ControlRequest {
        valid_until: Timestamp::UNIX_EPOCH,
        ..request
    };
    assert_eq!(receipt(fx.apply(&late)?)?, (ControlState::Accepted, true));
    let controller = fx.host.session_controller();
    let known = controller.receipt(&request)?.ok_or("no stored receipt")?;
    assert_eq!(receipt(known)?, (ControlState::Accepted, true));

    // The ID belongs to exactly this change of this device.
    let mut thief = fx.member.clone();
    thief.key_fingerprint = [9; 32];
    for other in [
        ControlRequest {
            change: ControlChange::Steer { text: "dig" },
            ..request
        },
        ControlRequest {
            change: ControlChange::Stop,
            ..request
        },
        ControlRequest {
            expected: request.expected + 1,
            ..request
        },
        ControlRequest {
            member: &thief,
            ..request
        },
    ] {
        assert_eq!(fx.apply(&other)?, NO_SUCH_CHAT);
    }
    assert!(matches!(
        fx.apply(&fx.request("r2", &id, WATER)?),
        Err(HostError::Busy(_))
    ));
    assert_eq!(fx.turns(), 1);
    Ok(())
}

#[tokio::test]
async fn an_old_revision_a_late_review_and_a_lost_device_change_nothing() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    let request = fx.request("r1", &id, WATER)?;
    let old = ControlRequest {
        expected: request.expected - 1,
        ..request
    };
    assert_eq!(
        fx.apply(&old)?,
        ControlOutcome::Conflict {
            current: Some(request.expected)
        }
    );
    let late = ControlRequest {
        valid_until: Timestamp::now(),
        ..request
    };
    assert_eq!(fx.apply(&late), Err(HostError::Revoked));
    let mut absent = fx.member.clone();
    absent.device = DeviceId::try_from_str("tablet")?;
    let absent = ControlRequest {
        member: &absent,
        ..request
    };
    assert_eq!(fx.apply(&absent), Err(HostError::Revoked));
    assert!(!fx.receipts().exists());
    assert_eq!(fx.turns(), 0);
    Ok(())
}

#[tokio::test]
async fn an_unfinished_receipt_of_an_earlier_process_is_never_repeated() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    for (request_id, change) in [("r1", WATER), ("r2", ControlChange::Stop)] {
        let request = fx.request(request_id, &id, change)?;
        let key = Key::of(&request)?;
        let earlier = Stored::new(&request, key, fx.host.inner.epoch + 1, Phase::Started);
        Receipts::new(fx.state.path()).create(&earlier)?;
        for _ in 0..2 {
            assert_eq!(
                receipt(fx.apply(&request)?)?,
                (ControlState::OutcomeUnknown, true)
            );
        }
    }
    assert!(idle(&*fx.host.inner.slot(&id)?.lock()?));
    assert_eq!(fx.turns(), 0);
    Ok(())
}

#[tokio::test]
async fn hidden_foreign_and_missing_chats_look_alike() -> TestResult {
    let fx = Fixture::new().await?;
    let root = fx.profile.path();
    let part = harw_session_store::PartId::parse(&"2".repeat(64))?;
    let isolated = fx.chat().await?;
    harw_session_store::bind_session(root, &isolated, &part)?;
    let unverifiable = fx.chat().await?;
    harw_session_store::bind_session(root, &unverifiable, &part)?;
    std::fs::write(
        root.join(format!(
            ".isolated/routes/{}.route.json",
            unverifiable.as_str()
        )),
        "{",
    )?;
    let foreign = fx.chat().await?;
    let tenant = TenantId::try_from_str("tenant-b")?;
    fx.edit(&foreign, |record| record.tenant = Some(tenant))?;
    let of_agent = fx.chat().await?;
    fx.edit(&of_agent, |record| {
        record.owner_agent = Some("agent".into())
    })?;

    for (index, id) in [isolated, unverifiable, foreign, of_agent, SessionId::new()]
        .iter()
        .enumerate()
    {
        for (kind, change) in [("steer", WATER), ("stop", ControlChange::Stop)] {
            let request_id = format!("{kind}-{index}");
            let request = fx.request(&request_id, id, change)?;
            assert_eq!(fx.apply(&request)?, NO_SUCH_CHAT);
        }
    }
    assert!(!fx.receipts().exists());
    assert_eq!(fx.turns(), 0);
    Ok(())
}

#[tokio::test]
async fn a_chat_without_a_known_creator_or_an_ended_one_is_refused() -> TestResult {
    let fx = Fixture::new().await?;
    let legacy = fx.chat().await?;
    fx.edit(&legacy, |record| record.creator_execution = None)?;
    let closed = fx.chat().await?;
    fx.edit(&closed, |record| record.state = HostedState::Closed)?;
    let interrupted = fx.chat().await?;
    fx.edit(&interrupted, |record| {
        record.state = HostedState::Interrupted;
    })?;
    for id in [&legacy, &closed, &interrupted] {
        for change in [WATER, ControlChange::Stop] {
            assert!(matches!(
                fx.apply(&fx.request("r1", id, change)?),
                Err(HostError::Denied(_))
            ));
        }
    }
    assert!(!fx.receipts().exists());
    assert_eq!(fx.turns(), 0);
    Ok(())
}

#[tokio::test]
async fn a_waiting_approval_is_never_touched() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    fx.driver.park.store(true, Ordering::SeqCst);
    fx.apply(&fx.request("r1", &id, WATER)?)?;
    fx.until(&id, |state| state.parked).await?;
    fx.approvals.issue(&id, approval())?;

    let request = fx.request("r2", &id, WATER)?;
    assert_eq!(
        receipt(fx.apply(&request)?)?,
        (ControlState::Accepted, false)
    );
    assert!(matches!(
        fx.apply(&fx.request("r3", &id, ControlChange::Stop)?),
        Err(HostError::Busy(_))
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let slot = fx.host.inner.slot(&id)?;
    let state = slot.lock()?;
    assert!(state.parked && state.lease.is_some());
    assert_eq!(state.record.state, HostedState::WaitingForApproval);
    assert_eq!(state.arbiter.depth(), 1);
    assert_eq!(fx.approvals.pending(&id)?.len(), 1);
    assert_eq!(fx.turns(), 1);
    Ok(())
}

#[tokio::test]
async fn a_stop_ends_the_running_turn_and_keeps_the_queue() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    fx.driver.hold.store(true, Ordering::SeqCst);
    fx.apply(&fx.request("r1", &id, WATER)?)?;
    fx.until(&id, |_| fx.turns() == 1).await?;
    let queued = fx.request("r2", &id, ControlChange::Steer { text: "dig" })?;
    fx.apply(&queued)?;

    let request = fx.request("r3", &id, ControlChange::Stop)?;
    assert_eq!(
        receipt(fx.apply(&request)?)?,
        (ControlState::Requested, false)
    );
    fx.until(&id, |_| fx.turns() == 2).await?;
    assert_eq!(receipt(fx.apply(&request)?)?, (ControlState::Ended, true));
    // The repeated stop did not reach the next turn.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(fx.host.inner.slot(&id)?.lock()?.arbiter.is_running());

    fx.driver.release.notify_one();
    fx.until(&id, idle).await?;
    let request = fx.request("r4", &id, ControlChange::Stop)?;
    assert_eq!(
        receipt(fx.apply(&request)?)?,
        (ControlState::AlreadyEnded, false)
    );
    assert_eq!(fx.turns(), 2);
    Ok(())
}

#[tokio::test]
async fn every_end_of_a_turn_completes_the_waiting_stops() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    let inner = &fx.host.inner;
    let slot = inner.slot(&id)?;
    for (request_id, outcome, expected) in [
        ("r1", TurnOutcome::Interrupted, ControlState::Ended),
        ("r2", TurnOutcome::Completed, ControlState::AlreadyEnded),
        (
            "r3",
            TurnOutcome::Failed("no provider".into()),
            ControlState::AlreadyEnded,
        ),
        (
            "r4",
            TurnOutcome::AwaitingApproval,
            ControlState::OutcomeUnknown,
        ),
    ] {
        let request = fx.request(request_id, &id, ControlChange::Stop)?;
        let started = Stored::new(&request, Key::of(&request)?, inner.epoch, Phase::Started);
        Receipts::new(fx.state.path()).create(&started)?;
        slot.lock()?.control_stops.push(PendingStop(started));
        assert_eq!(
            receipt(fx.apply(&request)?)?,
            (ControlState::Requested, true)
        );
        settle_stops(inner, &mut *slot.lock()?, &outcome);
        assert!(slot.lock()?.control_stops.is_empty());
        assert_eq!(receipt(fx.apply(&request)?)?, (expected, true));
    }
    Ok(())
}

#[tokio::test]
async fn a_damaged_receipt_never_acts() -> TestResult {
    let fx = Fixture::new().await?;
    let id = fx.chat().await?;
    let request = fx.request("r1", &id, WATER)?;
    let known = Stored::new(
        &request,
        Key::of(&request)?,
        fx.host.inner.epoch,
        Phase::Accepted,
    );
    Receipts::new(fx.state.path()).create(&known)?;
    let path = fx.only_receipt()?;
    let refused = || {
        matches!(fx.apply(&request), Err(HostError::Storage(_)))
            && matches!(
                fx.host.session_controller().receipt(&request),
                Err(HostError::Storage(_))
            )
    };
    let intact = std::fs::read_to_string(&path)?;
    std::fs::write(&path, intact.replace("\"version\":1", "\"version\":2"))?;
    assert!(refused());
    std::fs::write(&path, "{")?;
    assert!(refused());
    let elsewhere = fx.state.path().join("elsewhere.json");
    std::fs::write(&elsewhere, &intact)?;
    std::fs::remove_file(&path)?;
    std::os::unix::fs::symlink(&elsewhere, &path)?;
    assert!(refused());
    assert_eq!(fx.turns(), 0);
    Ok(())
}

#[test]
fn a_revision_is_never_zero() {
    assert_eq!(session_revision(Timestamp::UNIX_EPOCH), 1);
    assert_eq!(session_revision(Timestamp::MIN), 1);
}
