use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use harw_protocol::cloud_files_v2::{FrameBody, HostReply, HostRequest, SealedFileFrame};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_sealed_files::client::{
    CarrierError, CarrierFuture, FrameCarrier, FrameLane, KnownHost, Lane,
};
use harw_sealed_files::keys::{Arrival, FileEnd, FileKeys, FileRoute};
use harw_sealed_files::visit::HostVisit;

use super::super::tests::{client, target};
use super::remote::CommandState;
use super::*;
use crate::{OperatorCommandChannel, OperatorCommandEvent, OperatorCommandState};

/// What the host does with one request inside the seal.
enum Answer {
    Reply(HostReply),
    /// The connection breaks after the host has read the request.
    Lost,
    /// The connection takes no frame now.
    Busy,
}

type Handler = dyn Fn(&HostRequest) -> Answer + Send + Sync;

/// A host in memory with the real host end of the visit.
struct FakeHost {
    keys: Arc<FileKeys>,
    route: FileRoute,
    handler: Box<Handler>,
    refuse: Mutex<Option<CarrierError>>,
    seen: Mutex<Vec<HostRequest>>,
}

struct FakeCarrier(Arc<FakeHost>);

struct FakeLane {
    host: Arc<FakeHost>,
    visit: Mutex<HostVisit>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970");
    u64::try_from(now.as_millis()).expect("time fits")
}

fn keys() -> Arc<FileKeys> {
    Arc::new(FileKeys::generate().expect("file keys"))
}

fn end(node: &str, key: u8) -> FileEnd {
    FileEnd {
        node: NodeId::try_from_str(node).expect("valid node"),
        fingerprint: [key; 32],
    }
}

impl FakeHost {
    fn new(handler: impl Fn(&HostRequest) -> Answer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            keys: keys(),
            route: FileRoute {
                host: end("server-a", 1),
                client: end("caller-a", 2),
                tenant: Some("tenant".into()),
            },
            handler: Box::new(handler),
            refuse: Mutex::default(),
            seen: Mutex::default(),
        })
    }

    /// Offers both profiles and answers everything else with `handler`.
    fn offering(handler: impl Fn(&HostRequest) -> Answer + Send + Sync + 'static) -> Arc<Self> {
        Self::new(move |request| match request {
            HostRequest::RunProfiles => profiles(vec![fixed_row(), shell_row()]),
            request => handler(request),
        })
    }

    fn visit(self: &Arc<Self>) -> Arc<HostClient> {
        let route = FileRoute {
            tenant: None,
            ..self.route.clone()
        };
        let known = KnownHost {
            route,
            issuer: None,
        };
        let carrier = Arc::new(FakeCarrier(Arc::clone(self)));
        Arc::new(HostClient::new(carrier, keys(), known))
    }

    async fn offer(
        self: &Arc<Self>,
        commands: &OperatorCommandClient,
    ) -> Result<Option<OperatorCommandConnection>> {
        commands.sealed_offer(self.visit(), Box::new(())).await
    }

    async fn connected(
        self: &Arc<Self>,
        commands: &OperatorCommandClient,
    ) -> OperatorCommandConnection {
        self.offer(commands)
            .await
            .expect("host answers")
            .expect("host offers commands")
    }

    async fn reopened(
        self: &Arc<Self>,
        commands: &OperatorCommandClient,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandConnection> {
        commands
            .sealed_for_receipt(self.visit(), Box::new(()), receipt)
            .await
    }

    /// The command requests that reached the host, in order.
    fn commands(&self) -> Vec<&'static str> {
        lock(&self.seen)
            .iter()
            .filter_map(|request| match request {
                HostRequest::RunProfiles => None,
                HostRequest::RunStart { .. } => Some("start"),
                HostRequest::RunStatus { .. } => Some("status"),
                HostRequest::RunCancel { .. } => Some("cancel"),
                _ => Some("other"),
            })
            .collect()
    }

    fn polled(&self) -> Vec<(u64, u64)> {
        lock(&self.seen)
            .iter()
            .filter_map(|request| match request {
                HostRequest::RunStatus {
                    stdout_from,
                    stderr_from,
                    ..
                } => Some((*stdout_from, *stderr_from)),
                _ => None,
            })
            .collect()
    }
}

impl FrameCarrier for FakeCarrier {
    fn lane(&self, _: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
        let host = Arc::clone(&self.0);
        Box::pin(async move {
            let refuse = *lock(&host.refuse);
            if let Some(error) = refuse {
                return Err(error);
            }
            let visit = HostVisit::new(Arc::clone(&host.keys), host.route.clone(), None)
                .map_err(|_| CarrierError::Unsupported)?;
            let lane: Arc<dyn FrameLane> = Arc::new(FakeLane {
                host,
                visit: Mutex::new(visit),
            });
            Ok(lane)
        })
    }

    fn learned(&self, _: &str, _: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {}

    fn retire(&self) {}
}

impl FakeLane {
    fn answer(&self, body: FrameBody) -> std::result::Result<FrameBody, CarrierError> {
        let mut visit = lock(&self.visit);
        let record = match body {
            FrameBody::Hello(hello) => {
                let client = &self.host.route.client;
                let arrival = Arrival::Direct {
                    node: &client.node,
                    fingerprint: &client.fingerprint,
                };
                let context = visit.hello(&hello, arrival, now_ms());
                return Ok(context.map_or(FrameBody::Refused, FrameBody::Context));
            }
            FrameBody::Open(open) => {
                let opened = visit.open(&open, now_ms(), || true);
                return Ok(opened.map_or(FrameBody::Refused, FrameBody::Record));
            }
            FrameBody::Record(record) => record,
            _ => return Ok(FrameBody::Refused),
        };
        let (number, clear) = visit
            .open_record(&record, now_ms())
            .map_err(|_| CarrierError::Offline)?;
        let request = HostRequest::decode(&clear).map_err(|_| CarrierError::Offline)?;
        let answer = (self.host.handler)(&request);
        if !matches!(answer, Answer::Busy) {
            lock(&self.host.seen).push(request);
        }
        let reply = match answer {
            Answer::Reply(reply) => reply,
            Answer::Lost => return Err(CarrierError::Offline),
            Answer::Busy => return Err(CarrierError::Busy),
        };
        let clear = reply.encode().map_err(|_| CarrierError::Offline)?;
        visit
            .seal_record(number, &clear, now_ms())
            .map(FrameBody::Record)
            .map_err(|_| CarrierError::Offline)
    }
}

impl FrameLane for FakeLane {
    fn peer(&self) -> Option<FileEnd> {
        Some(self.host.route.host.clone())
    }

    fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame> {
        Box::pin(async move {
            let body = FrameBody::from_frame(&frame).map_err(|_| CarrierError::Offline)?;
            self.answer(body)?
                .into_frame()
                .map_err(|_| CarrierError::Offline)
        })
    }

    fn retire(&self) {}
}

fn commands() -> OperatorCommandClient {
    client(&target("server-a", "11", 443), "caller-a", 4)
}

const PRIVATE: &str = "private-argument";

fn argv() -> Vec<String> {
    vec!["/usr/bin/printf".into(), PRIVATE.into()]
}

fn fixed_row() -> RunProfile {
    RunProfile {
        id: "ops".into(),
        account: "harw_ops".into(),
        folders: vec!["scratch".into()],
        mode: RunMode::Argv { argv: argv() },
        interpreter: None,
    }
}

fn shell_row() -> RunProfile {
    RunProfile {
        id: "shell".into(),
        account: "harw_shell".into(),
        folders: vec!["scratch".into(), "reports".into()],
        mode: RunMode::Shell,
        interpreter: Some(vec!["/usr/bin/bash".into(), "-c".into()]),
    }
}

fn profiles(profiles: Vec<RunProfile>) -> Answer {
    Answer::Reply(HostReply::RunProfiles { profiles })
}

fn refused(refusal: HostRefusal) -> Answer {
    Answer::Reply(HostReply::Refused { refusal })
}

fn receipt_of(request: &HostRequest) -> remote::Receipt {
    match request {
        HostRequest::RunStart { receipt, .. }
        | HostRequest::RunStatus { receipt, .. }
        | HostRequest::RunCancel { receipt } => receipt.clone(),
        _ => panic!("only command requests have a receipt"),
    }
}

fn state(
    request: &HostRequest,
    state: CommandState,
    stdout_bytes: u64,
    stderr_bytes: u64,
) -> remote::CommandStatus {
    remote::CommandStatus {
        receipt: receipt_of(request),
        profile: "ops".into(),
        cwd: "scratch".into(),
        state,
        exit_code: (state == CommandState::Exited).then_some(0),
        signal: None,
        stdout_bytes,
        stderr_bytes,
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

fn run(status: remote::CommandStatus, stdout: &[u8], stderr: &[u8]) -> Answer {
    Answer::Reply(HostReply::Run {
        status,
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    })
}

fn running(request: &HostRequest) -> Answer {
    run(state(request, CommandState::Running, 0, 0), &[], &[])
}

fn fixed_intent(connection: &OperatorCommandConnection) -> crate::OperatorCommandIntent {
    connection
        .prepare("ops", "scratch", argv())
        .expect("valid intent")
}

/// Submits the fixed command and returns its connection.
async fn started(host: &Arc<FakeHost>) -> OperatorCommandConnection {
    let mut connection = host.connected(&commands()).await;
    let mut intent = fixed_intent(&connection);
    let status = connection.submit(&mut intent).await.expect("it starts");
    assert!(status.sealed && connection.is_streaming());
    assert_eq!(status.receipt.token(), intent.receipt().token());
    connection
}

#[tokio::test]
async fn a_host_that_clearly_has_no_commands_leaves_the_direct_route() {
    for error in [CarrierError::Unsupported, CarrierError::Revoked] {
        let host = FakeHost::offering(running);
        *lock(&host.refuse) = Some(error);
        assert!(matches!(host.offer(&commands()).await, Ok(None)));
    }
    let mut two_folders = fixed_row();
    two_folders.folders.push("reports".into());
    let mut no_interpreter = shell_row();
    no_interpreter.interpreter = None;
    for row in [two_folders, no_interpreter] {
        let host = FakeHost::new(move |_| profiles(vec![row.clone()]));
        assert!(matches!(host.offer(&commands()).await, Ok(None)));
        assert!(host.commands().is_empty());
    }
    for refusal in [
        HostRefusal::Unsupported,
        HostRefusal::NotShared,
        HostRefusal::Revoked,
    ] {
        let host = FakeHost::new(move |_| refused(refusal));
        assert!(matches!(host.offer(&commands()).await, Ok(None)));
        assert!(host.commands().is_empty());
    }
}

#[tokio::test]
async fn an_unclear_error_never_changes_the_route() {
    for (error, expected) in [
        (CarrierError::Offline, OperatorCommandError::Unavailable),
        (CarrierError::LaneRefused, OperatorCommandError::Unavailable),
        (CarrierError::Locked, OperatorCommandError::Unavailable),
        (CarrierError::Busy, OperatorCommandError::Busy),
        (
            CarrierError::IdentityChanged,
            OperatorCommandError::ForeignSource,
        ),
    ] {
        let host = FakeHost::offering(running);
        *lock(&host.refuse) = Some(error);
        assert_eq!(host.offer(&commands()).await.err(), Some(expected));
    }
    let same_id = || {
        let mut shell = shell_row();
        shell.id = fixed_row().id;
        profiles(vec![fixed_row(), shell])
    };
    for (host, expected) in [
        (FakeHost::new(|_| Answer::Busy), OperatorCommandError::Busy),
        (
            FakeHost::new(|_| Answer::Lost),
            OperatorCommandError::Unavailable,
        ),
        (
            FakeHost::new(|_| Answer::Reply(HostReply::Cancelled)),
            OperatorCommandError::Protocol,
        ),
        (
            FakeHost::new(move |_| same_id()),
            OperatorCommandError::Protocol,
        ),
        (
            FakeHost::new(|_| refused(HostRefusal::Unavailable)),
            OperatorCommandError::Unavailable,
        ),
    ] {
        assert_eq!(host.offer(&commands()).await.err(), Some(expected));
        assert!(host.commands().is_empty());
    }
}

#[tokio::test]
async fn the_offer_keeps_what_the_receipt_covers() {
    let host = FakeHost::offering(running);
    let connection = host.connected(&commands()).await;
    assert!(connection.is_sealed());
    assert_eq!(connection.node_id(), "server-a");
    let [fixed] = connection.profiles() else {
        panic!("one fixed profile expected");
    };
    assert_eq!((fixed.cwd.as_str(), &fixed.argv), ("scratch", &argv()));
    let [shell] = connection.expression_profiles() else {
        panic!("one shell profile expected");
    };
    assert_eq!(shell.cwds, ["scratch", "reports"]);
    assert_eq!(shell.interpreter, ["/usr/bin/bash", "-c"]);

    // A host without any profile still offers the route.
    let host = FakeHost::new(|_| profiles(Vec::new()));
    assert!(host.connected(&commands()).await.profiles().is_empty());
}

#[tokio::test]
async fn a_lost_start_is_never_sent_again() {
    let host = FakeHost::offering(|request| match request {
        HostRequest::RunStart { .. } => Answer::Lost,
        request => running(request),
    });
    let client = commands();
    let mut connection = host.connected(&client).await;
    let mut other = host.connected(&client).await;
    let mut intent = fixed_intent(&connection);
    let token = intent.receipt().token();
    assert!(token.starts_with("sealed1:"));
    let status = connection
        .submit(&mut intent)
        .await
        .expect("the status answers");
    assert!(status.sealed);
    assert_eq!(status.receipt.token(), token);
    for connection in [&mut connection, &mut other] {
        assert_eq!(
            connection.submit(&mut intent).await.err(),
            Some(OperatorCommandError::Invalid)
        );
    }
    let mut second = fixed_intent(&connection);
    assert_eq!(
        connection.submit(&mut second).await.err(),
        Some(OperatorCommandError::Invalid)
    );
    assert_eq!(host.commands(), ["start", "status"]);
}

#[tokio::test]
async fn a_start_reports_what_is_known_about_it() {
    for (refusal, expected) in [
        (HostRefusal::NotShared, OperatorCommandError::Denied),
        (HostRefusal::Revoked, OperatorCommandError::Denied),
        (HostRefusal::Conflict, OperatorCommandError::Conflict),
        (HostRefusal::Busy, OperatorCommandError::Busy),
        (HostRefusal::Unsupported, OperatorCommandError::Invalid),
        (HostRefusal::Unavailable, OperatorCommandError::Unavailable),
        (
            HostRefusal::OutcomeUnknown,
            OperatorCommandError::OutcomeUnknown,
        ),
        (HostRefusal::Changed, OperatorCommandError::OutcomeUnknown),
    ] {
        let host = FakeHost::offering(move |_| refused(refusal));
        let mut connection = host.connected(&commands()).await;
        let mut intent = fixed_intent(&connection);
        assert_eq!(
            connection.submit(&mut intent).await.err(),
            Some(expected),
            "{refusal:?}"
        );
        assert!(!connection.is_streaming());
        assert_eq!(host.commands(), ["start"]);
    }
    let foreign = FakeHost::offering(|request| {
        let mut status = state(request, CommandState::Running, 0, 0);
        status.cwd = "reports".into();
        run(status, &[], &[])
    });
    let mut connection = foreign.connected(&commands()).await;
    let mut intent = fixed_intent(&connection);
    assert_eq!(
        connection.submit(&mut intent).await.err(),
        Some(OperatorCommandError::OutcomeUnknown)
    );
    assert_eq!(foreign.commands(), ["start"]);
}

#[tokio::test]
async fn a_command_outside_the_offer_is_not_sent() {
    let host = FakeHost::offering(running);
    let client = commands();
    let mut connection = host.connected(&client).await;
    let mut reviewed = connection.expression_profiles()[0].clone();
    reviewed.account = "other".into();
    for intent in [
        connection.prepare("ops", "reports", argv()),
        connection.prepare("ops", "scratch", vec!["/usr/bin/true".into()]),
        connection.prepare_expression(&reviewed, "scratch", "id"),
    ] {
        let mut intent = intent.expect("valid intent");
        assert_eq!(
            connection.submit(&mut intent).await.err(),
            Some(OperatorCommandError::Invalid)
        );
    }
    assert!(host.commands().is_empty());
}

#[tokio::test]
async fn after_a_restart_a_sealed_receipt_only_asks_for_the_status() {
    let host = FakeHost::offering(running);
    let connection = started(&host).await;
    drop(connection);
    let token = {
        let connection = host.connected(&commands()).await;
        fixed_intent(&connection).receipt().token()
    };
    lock(&host.seen).clear();

    let restarted = commands();
    let receipt = OperatorCommandReceipt::parse(&token).expect("saved receipt opens");
    assert!(receipt.is_sealed());
    let mut connection = host
        .reopened(&restarted, &receipt)
        .await
        .expect("host is there");
    assert!(connection.profiles().is_empty() && connection.expression_profiles().is_empty());
    let status = connection.status(&receipt).await.expect("status answers");
    assert!(status.sealed);
    assert_eq!(status.receipt.token(), token);
    assert_eq!(
        connection.status(&receipt).await.err(),
        Some(OperatorCommandError::Invalid)
    );
    assert_eq!(host.commands(), ["status"]);
}

#[tokio::test]
async fn a_downgraded_host_is_unavailable_and_never_asked_directly() {
    let host = FakeHost::offering(|_| refused(HostRefusal::Unsupported));
    let client = commands();
    let receipt = {
        let connection = host.connected(&client).await;
        fixed_intent(&connection).receipt()
    };
    // The host kept the files but no longer offers commands.
    let mut connection = host
        .reopened(&client, &receipt)
        .await
        .expect("the visit opens");
    assert_eq!(
        connection.status(&receipt).await.err(),
        Some(OperatorCommandError::Unavailable)
    );
    // The host lost the whole route.
    *lock(&host.refuse) = Some(CarrierError::Unsupported);
    assert_eq!(
        host.reopened(&client, &receipt).await.err(),
        Some(OperatorCommandError::Unavailable)
    );
    assert_eq!(host.commands(), ["status"]);
}

/// The test client has no Tor storage, and only a direct dial names that.
#[tokio::test]
async fn the_route_of_a_connection_follows_the_receipt() {
    let kind = |result: crate::Result<OperatorCommandConnection>| match result {
        Err(SdkError::RemoteConnect(error)) => error.kind(),
        _ => panic!("nothing can be dialed here"),
    };
    let direct = commands();
    let old = direct
        .prepare("ops", "scratch", argv())
        .expect("valid intent")
        .receipt();
    let sealed = old.clone().with_route(true);
    assert_eq!(
        kind(direct.connect_receipt(&sealed).await),
        crate::RemoteConnectErrorKind::UnsupportedRoute
    );

    let temp = tempfile::tempdir().expect("private directory");
    let home = SealedFilesHome::open(&temp.path().join("files")).expect("file keys");
    let client = commands().with_sealed_files(home);
    assert_eq!(
        kind(client.connect_receipt(&sealed).await),
        crate::RemoteConnectErrorKind::Unavailable
    );
    assert_eq!(
        kind(client.connect().await),
        crate::RemoteConnectErrorKind::Unavailable
    );
    assert_eq!(
        kind(client.connect_receipt(&old).await),
        crate::RemoteConnectErrorKind::MissingOnionStorage
    );
    let foreign = super::super::tests::client(&target("server-b", "11", 443), "caller-a", 4);
    assert_eq!(
        kind(foreign.connect_receipt(&sealed).await),
        crate::RemoteConnectErrorKind::PinMismatch
    );
}

#[tokio::test]
async fn a_cancel_is_sent_once_and_a_refusal_leaves_the_outcome_open() {
    let client = commands();
    let refusing = FakeHost::offering(|request| match request {
        HostRequest::RunCancel { .. } => refused(HostRefusal::NotShared),
        request => running(request),
    });
    let lost = FakeHost::offering(|request| match request {
        HostRequest::RunCancel { .. } => Answer::Lost,
        request => running(request),
    });
    for host in [refusing, lost] {
        let mut connection = host.connected(&client).await;
        let receipt = fixed_intent(&connection).receipt();
        for expected in [
            OperatorCommandError::OutcomeUnknown,
            OperatorCommandError::Invalid,
        ] {
            assert_eq!(connection.cancel(&receipt).await.err(), Some(expected));
        }
        assert_eq!(host.commands(), ["cancel"]);
    }

    let host = FakeHost::offering(|request| match request {
        HostRequest::RunCancel { .. } => Answer::Reply(HostReply::Cancelled),
        request => run(state(request, CommandState::Cancelling, 0, 0), &[], &[]),
    });
    let mut connection = host.connected(&client).await;
    let receipt = fixed_intent(&connection).receipt();
    let status = connection.cancel(&receipt).await.expect("cancel answers");
    assert!(status.sealed);
    assert_eq!(status.state, OperatorCommandState::Cancelling);
    assert_eq!(host.commands(), ["cancel", "status"]);
}

#[tokio::test]
async fn output_arrives_in_bounded_blocks_and_ends_with_the_final_state() {
    let host = FakeHost::offering(|request| match request {
        HostRequest::RunStatus { stdout_from, .. } => match *stdout_from {
            0 => run(
                state(request, CommandState::Running, 5000, 2),
                &[b'a'; 5000],
                b"e1",
            ),
            // The command has ended, but this answer does not hold everything.
            5000 => run(state(request, CommandState::Exited, 5003, 4), b"end", &[]),
            _ => run(state(request, CommandState::Exited, 5003, 4), &[], b"e2"),
        },
        request => running(request),
    });
    let mut connection = started(&host).await;
    let mut blocks = Vec::new();
    let finished = loop {
        match connection.next_event().await.expect("output continues") {
            OperatorCommandEvent::Output(block) => {
                blocks.push((block.channel, block.offset, block.bytes.len()));
            }
            OperatorCommandEvent::Finished(status) => break status,
        }
    };
    assert_eq!(
        blocks,
        [
            (OperatorCommandChannel::Stdout, 0, 4096),
            (OperatorCommandChannel::Stdout, 4096, 904),
            (OperatorCommandChannel::Stderr, 0, 2),
            (OperatorCommandChannel::Stdout, 5000, 3),
            (OperatorCommandChannel::Stderr, 2, 2),
        ]
    );
    assert!(finished.sealed);
    assert_eq!(finished.state, OperatorCommandState::Exited);
    assert_eq!(host.polled(), [(0, 0), (5000, 2), (5003, 2)]);
    assert!(!connection.is_streaming());
    assert_eq!(
        connection.next_event().await.err(),
        Some(OperatorCommandError::Invalid)
    );
}

#[tokio::test]
async fn output_of_the_start_answer_is_shown_like_any_other() {
    let host =
        FakeHost::offering(|request| run(state(request, CommandState::Exited, 2, 0), b"ok", &[]));
    let mut connection = started(&host).await;
    assert!(matches!(
        connection.next_event().await,
        Ok(OperatorCommandEvent::Output(block)) if block.bytes == b"ok"
    ));
    assert!(matches!(
        connection.next_event().await,
        Ok(OperatorCommandEvent::Finished(_))
    ));
    assert_eq!(host.commands(), ["start"]);

    let silent =
        FakeHost::offering(|request| run(state(request, CommandState::Exited, 0, 0), &[], &[]));
    let mut connection = silent.connected(&commands()).await;
    let mut intent = fixed_intent(&connection);
    let status = connection.submit(&mut intent).await.expect("command ends");
    assert_eq!(status.state, OperatorCommandState::Exited);
    assert!(!connection.is_streaming());
}

#[tokio::test]
async fn missing_or_foreign_output_leaves_the_outcome_open() {
    let missing = FakeHost::offering(|request| match request {
        HostRequest::RunStatus { .. } => run(state(request, CommandState::Exited, 5, 0), &[], &[]),
        request => running(request),
    });
    let foreign = FakeHost::offering(|request| match request {
        HostRequest::RunStatus { .. } => {
            let mut status = state(request, CommandState::Exited, 0, 0);
            status.profile = "other".into();
            run(status, &[], &[])
        }
        request => running(request),
    });
    let withdrawn = FakeHost::offering(|request| match request {
        HostRequest::RunStatus { .. } => refused(HostRefusal::NotShared),
        request => running(request),
    });
    for (host, expected) in [
        (missing, OperatorCommandError::OutcomeUnknown),
        (foreign, OperatorCommandError::OutcomeUnknown),
        (withdrawn, OperatorCommandError::StreamDenied),
    ] {
        let mut connection = started(&host).await;
        for expected in [expected, OperatorCommandError::Invalid] {
            assert_eq!(connection.next_event().await.err(), Some(expected));
        }
        assert_eq!(host.commands(), ["start", "status"]);
    }
}

#[tokio::test]
async fn a_dropped_read_loses_no_output() {
    let host = FakeHost::offering(|request| match request {
        HostRequest::RunStatus { stdout_from: 0, .. } => {
            run(state(request, CommandState::Running, 1, 0), b"a", &[])
        }
        HostRequest::RunStatus { .. } => run(state(request, CommandState::Exited, 2, 0), b"b", &[]),
        request => running(request),
    });
    let mut connection = started(&host).await;
    let mut read = Vec::new();
    let mut dropped = 0;
    loop {
        let event = tokio::time::timeout(Duration::from_millis(100), connection.next_event()).await;
        match event {
            Err(_) => dropped += 1,
            Ok(Ok(OperatorCommandEvent::Output(block))) => read.extend(block.bytes),
            Ok(Ok(OperatorCommandEvent::Finished(_))) => break,
            Ok(Err(error)) => panic!("{error}"),
        }
    }
    assert!(dropped > 0);
    assert_eq!(read, b"ab");
}

#[tokio::test]
async fn a_busy_host_is_read_again() {
    let asked = AtomicBool::new(false);
    let host = FakeHost::offering(move |request| match request {
        HostRequest::RunStatus { .. } if !asked.swap(true, Ordering::Relaxed) => {
            refused(HostRefusal::Busy)
        }
        HostRequest::RunStatus { .. } => run(state(request, CommandState::Exited, 0, 0), &[], &[]),
        request => running(request),
    });
    let mut connection = started(&host).await;
    assert!(matches!(
        connection.next_event().await,
        Ok(OperatorCommandEvent::Finished(_))
    ));
    assert_eq!(host.commands(), ["start", "status", "status"]);
}

#[tokio::test]
async fn an_intent_or_receipt_of_the_other_route_is_refused() {
    let host = FakeHost::offering(running);
    let client = commands();
    let mut connection = host.connected(&client).await;
    let mut direct = client
        .prepare("ops", "scratch", argv())
        .expect("valid intent");
    let old = direct.receipt();
    assert!(!old.is_sealed());
    let invalid = Some(OperatorCommandError::Invalid);
    assert_eq!(connection.submit(&mut direct).await.err(), invalid);
    assert_eq!(connection.status(&old).await.err(), invalid);
    assert_eq!(connection.cancel(&old).await.err(), invalid);
    assert_eq!(host.reopened(&client, &old).await.err(), invalid);
    // A direct connection cannot be made here, but all operations ask this.
    for (connection, command) in [(false, true), (true, false)] {
        assert_eq!(
            super::super::require_same_route(connection, command).err(),
            invalid
        );
    }
    assert!(host.commands().is_empty());
}

#[tokio::test]
async fn debug_output_of_a_sealed_intent_hides_the_command() {
    let host = FakeHost::offering(running);
    let connection = host.connected(&commands()).await;
    let shell = connection.expression_profiles()[0].clone();
    let expression = connection
        .prepare_expression(&shell, "reports", "echo private-expression")
        .expect("valid intent");
    let fixed = fixed_intent(&connection);
    assert!(expression.receipt().is_sealed() && fixed.receipt().is_sealed());
    for intent in [expression, fixed] {
        let shown = format!("{intent:?}");
        for hidden in ["private", "printf", "echo", "server-a", "reports"] {
            assert!(!shown.contains(hidden));
        }
    }
}
