use super::super::tests::{ACTOR, fixture, line, tail};
use super::*;

use std::process::{Child, Command, Stdio};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CHILD_HOME: &str = "HARW_TEST_DOD_OWNER_HOME";
const CHILD_GATEWAY_UID: &str = "HARW_TEST_DOD_GATEWAY_UID";
const CHILD_STOPPED: &str = "HARW_TEST_DOD_OWNER_STOPPED";

fn fixture_log(home: &Path) -> io::Result<DecisionLog> {
    let path = home.join("decisions");
    Ok(DecisionLog {
        directory: File::open(&path)?,
        path,
    })
}

#[test]
fn isolated_owner_child() -> TestResult {
    let Some(home) = std::env::var_os(CHILD_HOME).map(PathBuf::from) else {
        return Ok(());
    };
    let gateway_uid = std::env::var(CHILD_GATEWAY_UID)?.parse()?;
    let decisions = fixture_log(&home)?;
    let owner = fixture(&home)?;
    {
        let mut live = owner.live.lock().map_err(|_| invalid())?;
        let super::super::Live {
            header,
            dispatcher,
            last_poll,
            ..
        } = &mut *live;
        recover_answer(&owner.ns, header, dispatcher, owner.config, &decisions)?;
        *last_poll = Some(Instant::now());
    }
    if std::env::var_os(CHILD_STOPPED).is_some() {
        owner.invalidate();
    }
    let path = home.join("owner.sock");
    let listener = UnixListener::bind(&path)?;
    serve(
        listener,
        &owner,
        &decisions,
        &home,
        gateway_uid,
        |_, live, _| {
            // This fixture injects a verified triage finding without accessing the
            // installed Sentinel, owner state, model routes or Warden.
            DodWatch::current(live)
        },
    )?;
    Ok(())
}

struct OwnerProcess {
    child: Child,
    socket: PathBuf,
}

impl Drop for OwnerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.socket);
    }
}

impl OwnerProcess {
    fn start(home: &Path, gateway_uid: u32) -> TestResult<Self> {
        Self::spawn(home, gateway_uid, false)
    }

    fn spawn(home: &Path, gateway_uid: u32, stopped: bool) -> TestResult<Self> {
        let test = format!(
            "{}::isolated_owner_child",
            module_path!().split_once("::").ok_or_else(invalid)?.1
        );
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD_HOME, home)
            .env(CHILD_GATEWAY_UID, gateway_uid.to_string())
            .stdout(Stdio::null());
        if stopped {
            command.env(CHILD_STOPPED, "1");
        }
        let mut process = Self {
            child: command.spawn()?,
            socket: home.join("owner.sock"),
        };
        let deadline = Instant::now() + IO_TIMEOUT;
        while !process.socket.exists() {
            if process.child.try_wait()?.is_some() || Instant::now() >= deadline {
                return Err("isolated DoD owner did not bind".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(process)
    }

    fn connect(&self) -> io::Result<(UnixStream, Ready)> {
        let mut stream = connect(&self.socket)?;
        peer(&stream, rustix::process::geteuid().as_raw())?;
        let ready = receive(&mut stream, MAX_REQUEST)?;
        Ok((stream, ready))
    }
}

fn seed(home: &Path) -> TestResult<wire::AnswerRequest> {
    let decisions = home.join("decisions");
    fs::create_dir(&decisions)?;
    fs::set_permissions(&decisions, fs::Permissions::from_mode(0o2750))?;
    let lock = decisions.join(DECISION_LOCK);
    fs::write(&lock, [])?;
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o640))?;
    let owner = fixture(home)?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    owner.ingest(tail(Vec::new()), now)?;
    owner.ingest(tail(vec![line(1, 4)?]), now)?;
    let ticket = owner
        .inbox(now)?
        .questions
        .first()
        .ok_or_else(invalid)?
        .ticket
        .clone();
    Ok(wire::AnswerRequest {
        request_id: FindingId::new().to_string(),
        ticket,
        answer: wire::TriageAnswer::TreatNormally,
    })
}

fn prepare(
    owner: &OwnerProcess,
    log: &DecisionLog,
    request: &wire::AnswerRequest,
) -> TestResult<(UnixStream, File, Reply)> {
    let (mut stream, ready) = owner.connect()?;
    assert_eq!(ready.version, VERSION);
    assert_eq!(ready.decisions, log.identity()?);
    let lock = log.try_lock()?;
    send(
        &mut stream,
        &Request::Prepare {
            generation: ready.generation.clone(),
            actor: ACTOR.into(),
            request: request.clone(),
        },
        MAX_REQUEST,
    )?;
    let reply: Reply = receive(&mut stream, MAX_REPLY)?;
    if let Reply::Prepared(lease) = &reply {
        assert_eq!(lease.generation, ready.generation);
        assert_eq!(lease.receipt.request, *request);
    }
    Ok((stream, lock, reply))
}

#[test]
fn ipc_connection_loss_before_decision_leaves_exact_question_open() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (stream, lock, reply) = prepare(&owner, &log, &request)?;
    let Reply::Prepared(first) = reply else {
        return Err("first preparation refused".into());
    };
    drop(lock);
    drop(stream);

    let (mut stream, lock, reply) = prepare(&owner, &log, &request)?;
    let Reply::Prepared(second) = reply else {
        return Err("question was not retryable".into());
    };
    assert_ne!(first.lease_id, second.lease_id);
    assert!(log.read(&lock)?.is_none());
    drop(lock);
    // Apply without a durable gateway decision never mutates the dispatcher.
    send(
        &mut stream,
        &Request::Apply {
            lease_id: first.lease_id,
        },
        MAX_REQUEST,
    )?;
    assert!(matches!(
        receive::<Reply>(&mut stream, MAX_REPLY)?,
        Reply::Error(ServiceError::Denied)
    ));
    Ok(())
}

#[test]
fn ipc_committed_answer_recovers_exact_receipt_across_daemon_restart() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (stream, lock, reply) = prepare(&owner, &log, &request)?;
    let Reply::Prepared(lease) = reply else {
        return Err("answer not prepared".into());
    };
    commit_prepared(
        &log,
        &lock,
        &stream,
        &lease,
        |rename| rename(),
        || lease.expires_unix,
    )?;
    // Kill before releasing the decision lock or sending Apply. The first
    // process cannot have saved the answer checkpoint or returned a receipt.
    drop(owner);
    drop(stream);
    drop(lock);

    let restarted = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (_, lock, reply) = prepare(&restarted, &log, &request)?;
    let Reply::Receipt(receipt) = reply else {
        return Err("missing recovered receipt".into());
    };
    assert_eq!(receipt, lease.receipt);
    assert_eq!(receipt.disposition, wire::AnswerDisposition::TriageQueued);
    drop(lock);

    let (mut stream, ready) = restarted.connect()?;
    assert_ne!(ready.generation, lease.generation);
    send(
        &mut stream,
        &Request::Snapshot {
            request: wire::SnapshotRequest {
                include_inbox: true,
                receipt_request_id: Some(request.request_id.clone()),
                ..Default::default()
            },
            options: DodOwnerReadOptions {
                question_paging: true,
                actor: Some(ACTOR.into()),
            },
        },
        MAX_REQUEST,
    )?;
    let Reply::Snapshot(snapshot) = receive(&mut stream, MAX_REPLY)? else {
        return Err("missing remote snapshot".into());
    };
    let inbox = snapshot.inbox.ok_or("inbox not projected")?;
    assert!(inbox.questions.is_empty());
    assert_eq!(inbox.receipt, Some(receipt));
    let journal = inbox.journal.ok_or("dispatcher journal not projected")?;
    assert_eq!(
        journal
            .rows
            .iter()
            .filter(|row| row.kind == wire::DispatchEventKind::AnswerSaved)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn ipc_expiry_is_checked_after_the_decision_file_is_staged() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (stream, lock, reply) = prepare(&owner, &log, &request)?;
    let Reply::Prepared(lease) = reply else {
        return Err("answer not prepared".into());
    };
    let now = std::cell::Cell::new(lease.expires_unix);
    let publish = commit_prepared(
        &log,
        &lock,
        &stream,
        &lease,
        |rename| {
            assert!(log.path.join(STAGED_DECISION).is_file());
            assert!(!log.path.join(DECISION).exists());
            now.set(lease.expires_unix + 1);
            rename()
        },
        || now.get(),
    );
    assert!(matches!(publish, Err(PortError::Denied(_))));
    assert!(!log.path.join(STAGED_DECISION).exists());
    assert!(log.read(&lock)?.is_none());
    Ok(())
}

#[test]
fn ipc_daemon_death_after_prepare_refuses_decision_at_final_rename() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (stream, lock, reply) = prepare(&owner, &log, &request)?;
    let Reply::Prepared(lease) = reply else {
        return Err("answer not prepared".into());
    };
    let publish = commit_prepared(
        &log,
        &lock,
        &stream,
        &lease,
        |rename| {
            // The root decision file was already staged. Kill and reap the owner
            // before the final nonblocking peer observation and rename.
            assert!(log.path.join(STAGED_DECISION).is_file());
            drop(owner);
            rename()
        },
        || lease.expires_unix,
    );
    assert!(matches!(publish, Err(PortError::Busy(_))));
    assert!(!log.path.join(STAGED_DECISION).exists());
    assert!(log.read(&lock)?.is_none());
    drop(lock);
    drop(stream);

    let restarted = OwnerProcess::start(home.path(), rustix::process::geteuid().as_raw())?;
    let (_stream, _lock, reply) = prepare(&restarted, &log, &request)?;
    let Reply::Prepared(reopened) = reply else {
        return Err("question was not retryable".into());
    };
    assert_ne!(lease.generation, reopened.generation);
    assert_eq!(
        lease.receipt.request.ticket,
        reopened.receipt.request.ticket
    );
    Ok(())
}

#[test]
fn ipc_rejects_wrong_kernel_peer_and_oversized_request() -> TestResult {
    let home = tempfile::tempdir()?;
    let _ = seed(home.path())?;
    let local_uid = rustix::process::geteuid().as_raw();
    let wrong = OwnerProcess::start(home.path(), local_uid.saturating_add(1))?;
    assert!(wrong.connect().is_err());
    drop(wrong);

    let owner = OwnerProcess::start(home.path(), local_uid)?;
    let (mut stream, _) = owner.connect()?;
    stream.write_all(&((MAX_REQUEST + 1) as u32).to_be_bytes())?;
    assert!(receive::<Reply>(&mut stream, MAX_REPLY).is_err());
    // A bad frame cannot make readiness lie or poison another connection.
    owner.connect()?;
    Ok(())
}

#[test]
fn ipc_stopped_owner_says_why_and_refuses_an_answer() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = OwnerProcess::spawn(home.path(), rustix::process::geteuid().as_raw(), true)?;
    let (mut stream, _) = owner.connect()?;
    send(
        &mut stream,
        &Request::Snapshot {
            request: wire::SnapshotRequest {
                include_inbox: true,
                history: Some(wire::HistoryRequest::default()),
                ..Default::default()
            },
            options: DodOwnerReadOptions::default(),
        },
        MAX_REQUEST,
    )?;
    let Reply::Snapshot(snapshot) = receive(&mut stream, MAX_REPLY)? else {
        return Err("a stopped owner did not answer a read".into());
    };
    snapshot.validate()?;
    assert_eq!(snapshot.inbox, None);
    // The history does not need the dispatcher. Without a source it stays empty.
    let history = snapshot.history.ok_or("history")?;
    assert!(history.rows.is_empty() && !history.complete);
    let dispatcher = snapshot.dispatcher.ok_or("dispatcher")?;
    assert_eq!(dispatcher.state, wire::DispatcherState::Stopped);
    assert_eq!(dispatcher.stop, Some(wire::DispatcherStop::RunUnsettled));

    let (_stream, _lock, reply) = prepare(&owner, &log, &request)?;
    assert!(matches!(reply, Reply::Error(ServiceError::Unavailable)));
    drop(owner);
    assert!(!has_prepared_answer(&fixture(home.path())?.ns)?);
    Ok(())
}

#[test]
fn an_owner_that_stops_after_ready_stages_nothing() -> TestResult {
    let home = tempfile::tempdir()?;
    let request = seed(home.path())?;
    let log = fixture_log(home.path())?;
    let owner = fixture(home.path())?;
    let state = owner.ns.root_path().join(STATE);
    let before = fs::read(&state)?;
    owner.invalidate();
    let (mut client, mut server) = UnixStream::pair()?;
    serve_answer(
        &owner,
        &log,
        &mut server,
        &FindingId::new().to_string(),
        ACTOR,
        request,
        |_, _, _| true,
    )?;
    assert!(matches!(
        receive::<Reply>(&mut client, MAX_REPLY)?,
        Reply::Error(ServiceError::Unavailable)
    ));
    assert!(!has_prepared_answer(&owner.ns)?);
    assert_eq!(fs::read(&state)?, before);
    Ok(())
}

/// What a scripted owner service does after it received one read.
enum Script {
    Close,
    HoldOpen,
    Send(Box<Reply>),
}

struct Asked {
    result: Result<wire::Snapshot, PortError>,
    opens: usize,
    /// The reads as the service received them.
    reads: Vec<wire::SnapshotRequest>,
}

fn remote(home: &Path) -> io::Result<RemoteDodOwner> {
    Ok(RemoteDodOwner {
        socket: home.join("absent.sock"),
        owner_uid: 0,
        decisions: Arc::new(DecisionLog {
            directory: File::open(home)?,
            path: home.to_owned(),
        }),
        legacy: Arc::default(),
    })
}

/// Read through one scripted connection per step, each with its generation.
fn ask(
    remote: &RemoteDodOwner,
    request: &wire::SnapshotRequest,
    steps: Vec<(&str, Script)>,
) -> Asked {
    let (seen, reads) = std::sync::mpsc::channel();
    let mut steps = steps.into_iter();
    let mut opens = 0;
    let result = remote.snapshot_over(request.clone(), DodOwnerReadOptions::default(), || {
        opens += 1;
        let (generation, script) = steps.next().ok_or_else(invalid)?;
        let (client, mut server) = UnixStream::pair()?;
        client.set_read_timeout(Some(if matches!(script, Script::HoldOpen) {
            Duration::from_millis(50)
        } else {
            IO_TIMEOUT
        }))?;
        let seen = seen.clone();
        std::thread::spawn(move || {
            let Ok(Request::Snapshot { request, .. }) = receive(&mut server, MAX_REQUEST) else {
                return;
            };
            let _ = seen.send(request);
            match script {
                Script::Close => {}
                // Returns once the client gives up and closes its end.
                Script::HoldOpen => {
                    let _ = server.read(&mut [0; 1]);
                }
                Script::Send(reply) => {
                    let _ = send(&mut server, reply.as_ref(), MAX_REPLY);
                }
            }
        });
        Ok((client, generation.to_owned()))
    });
    drop(seen);
    Asked {
        result,
        opens,
        reads: reads.iter().collect(),
    }
}

fn answered() -> Script {
    let snapshot = Box::new(wire::Snapshot::no_assignments());
    Script::Send(Box::new(Reply::Snapshot(snapshot)))
}

fn newer_read() -> wire::SnapshotRequest {
    wire::SnapshotRequest {
        include_origin: true,
        history: Some(wire::HistoryRequest::default()),
        ..Default::default()
    }
}

#[test]
fn an_older_owner_service_is_asked_again_once_and_remembered() -> TestResult {
    let home = tempfile::tempdir()?;
    let remote = remote(home.path())?;
    let newer = newer_read();
    let older = wire::SnapshotRequest::default();

    // Nothing is remembered while no read succeeded.
    let asked = ask(
        &remote,
        &newer,
        vec![("first", Script::Close), ("first", Script::Close)],
    );
    assert!(matches!(asked.result, Err(PortError::Busy(_))));
    assert_eq!(asked.opens, 2);

    let asked = ask(
        &remote,
        &newer,
        vec![("first", Script::Close), ("first", answered())],
    );
    let snapshot = asked.result?;
    assert_eq!(snapshot.history, None);
    assert_eq!(snapshot, wire::Snapshot::no_assignments());
    assert_eq!(asked.opens, 2);
    assert_eq!(asked.reads, [newer.clone(), older.clone()]);

    let asked = ask(&remote, &newer, vec![("first", answered())]);
    assert_eq!(asked.result?, wire::Snapshot::no_assignments());
    assert_eq!(asked.opens, 1);
    assert_eq!(asked.reads, [older]);

    let asked = ask(&remote, &newer, vec![("second", answered())]);
    assert_eq!(asked.result?, wire::Snapshot::no_assignments());
    assert_eq!(asked.opens, 1);
    assert_eq!(asked.reads, [newer]);
    Ok(())
}

#[test]
fn only_a_close_on_the_newer_fields_is_asked_again() -> TestResult {
    let home = tempfile::tempdir()?;
    for (request, script) in [
        (wire::SnapshotRequest::default(), Script::Close),
        (newer_read(), Script::HoldOpen),
        (
            newer_read(),
            Script::Send(Box::new(Reply::Error(ServiceError::Unavailable))),
        ),
    ] {
        let remote = remote(home.path())?;
        let asked = ask(&remote, &request, vec![("first", script)]);
        assert!(matches!(asked.result, Err(PortError::Busy(_))));
        assert_eq!(asked.opens, 1);
        assert_eq!(asked.reads, [request]);
    }
    Ok(())
}
