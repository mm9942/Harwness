use super::*;
#[cfg(target_os = "linux")]
use crate::HostCommandExecutor as HostExecutor;
use crate::{CommandFrame, CommandOutput, CommandStdin};
#[cfg(target_os = "macos")]
use harw_job::DarwinExecutor as HostExecutor;
use harw_job::FsJobRecordStore;

harw_test_support::define_test_error!(pub(crate));

type Port = JobCommandPort<FsJobRecordStore, HostExecutor>;

fn port(dir: &std::path::Path) -> TestResult<Port> {
    JobCommandPort::host(dir).map_err(TestError::Unexpected)
}

fn sh(script: &str, timeout: Duration) -> CommandRequest {
    let mut request = CommandRequest::new("/bin/sh", "/tmp", timeout);
    request.args = vec!["-c".into(), script.into()];
    request.env = vec![("PATH".into(), "/usr/bin:/bin".into())];
    request
}

fn dir(tag: &str) -> TestResult<std::path::PathBuf> {
    harw_test_support::unique_tmp_created("harw-command", tag).map_err(ctx("tmp"))
}

fn walk(root: &std::path::Path) -> TestResult<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).map_err(ctx("read_dir"))? {
            let path = entry.map_err(ctx("entry"))?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

#[tokio::test]
async fn work_observer_only_sees_started_attempts_inside_its_scope() -> TestResult {
    let root = dir("work-observer")?;
    let port = port(&root)?;
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&receipts);
    let observer: crate::WorkObserver = Arc::new(move |work, observation| {
        if let Ok(mut rows) = events.lock() {
            rows.push((work.clone(), observation));
        }
    });
    let command = || sh("true", Duration::from_secs(20));
    let done = crate::with_work_observation(
        Some(Arc::clone(&observer)),
        port.run(command(), CancelToken::new()),
    )
    .await;
    assert!(done.is_success());
    let started = crate::with_work_observation(Some(Arc::clone(&observer)), port.start(command()))
        .await
        .map_err(TestError::Unexpected)?;
    assert!(started.done.await.is_success());
    let mut invalid = command();
    invalid.cwd = "relative".into();
    assert!(
        crate::with_work_observation(Some(observer), port.start(invalid))
            .await
            .is_err()
    );
    assert!(port.run(command(), CancelToken::new()).await.is_success());
    let rows = receipts
        .lock()
        .map_err(|_| TestError::Missing("observer"))?;
    let [(first, _), (second, _)] = rows.as_slice() else {
        return Err(TestError::Missing("one observation per confirmed start"));
    };
    assert_ne!(first, second);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn nested_and_detached_commands_cannot_inherit_an_outer_observer() {
    let observer: crate::WorkObserver = Arc::new(|_, _| {});
    crate::with_work_observation(Some(observer), async {
        assert!(crate::work_audit::current().is_some());
        crate::with_work_observation(None, async {
            assert!(crate::work_audit::current().is_none());
        })
        .await;
        assert!(matches!(
            tokio::spawn(async { crate::work_audit::current().is_none() }).await,
            Ok(true)
        ));
        assert!(crate::work_audit::current().is_some());
    })
    .await;
    assert!(crate::work_audit::current().is_none());
}

#[test]
fn reading_an_attempt_observation_does_not_consume_its_attestation() -> TestResult {
    let attested = AttemptCgroups::default();
    let attempt = harw_job::AttemptId::new("one-e1").map_err(ctx("attempt"))?;
    let other = harw_job::AttemptId::new("other-e1").map_err(ctx("other attempt"))?;
    let key = Some(harw_types::ContentDigest::of(b"observation"));
    attested.record(attempt.as_str(), "/harw.slice".into(), key);
    assert_eq!(attested.observation(&other), None);
    assert_eq!(attested.observation(&attempt), key);
    assert_eq!(
        attested
            .take(attempt.as_str())
            .and_then(|item| item.observation),
        key
    );
    assert_eq!(attested.observation(&attempt), None);
    Ok(())
}

#[tokio::test]
async fn output_and_exit_code_come_through_the_runtime() -> TestResult {
    let root = dir("ok")?;
    let outcome = port(&root)?
        .run(
            sh("echo out; echo err >&2; exit 3", Duration::from_secs(20)),
            CancelToken::new(),
        )
        .await;
    assert_eq!(outcome.end, CommandEnd::Exited, "{outcome:?}");
    assert_eq!(outcome.exit_code, 3);
    assert_eq!(outcome.stdout, b"out\n");
    assert_eq!(outcome.stderr, b"err\n");
    assert_eq!(outcome.combined.len(), 8);
    assert!(!outcome.truncated);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn the_environment_is_exactly_the_request_and_never_persisted() -> TestResult {
    let root = dir("env")?;
    let mut request = sh("echo \"$HARW_SECRET\"; pwd", Duration::from_secs(20));
    request
        .env
        .push(("HARW_SECRET".into(), "s3cret-value".into()));
    let outcome = port(&root)?.run(request, CancelToken::new()).await;
    let output = String::from_utf8_lossy(&outcome.stdout);
    let mut lines = output.lines();
    assert_eq!(lines.next(), Some("s3cret-value"), "{outcome:?}");
    // macOS resolves `/tmp` to `/private/tmp`; Linux reports `/tmp`.
    assert!(
        matches!(lines.next(), Some("/tmp" | "/private/tmp")),
        "unexpected working directory: {outcome:?}"
    );
    for entry in walk(&root)? {
        let text = std::fs::read(&entry).map_err(ctx("read"))?;
        assert!(
            !String::from_utf8_lossy(&text).contains("s3cret-value"),
            "{} keeps the secret",
            entry.display()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn the_deadline_kills_the_tree_and_keeps_partial_output() -> TestResult {
    let root = dir("deadline")?;
    let outcome = port(&root)?
        .run(
            sh("echo before; sleep 30", Duration::from_secs(1)),
            CancelToken::new(),
        )
        .await;
    assert_eq!(outcome.end, CommandEnd::TimedOut, "{outcome:?}");
    assert_eq!(outcome.stdout, b"before\n");
    assert!(outcome.elapsed < Duration::from_secs(15));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn the_output_budget_stops_the_job() -> TestResult {
    let root = dir("budget")?;
    let mut request = sh("yes x", Duration::from_secs(20));
    request.max_output_bytes = 4096;
    let outcome = port(&root)?.run(request, CancelToken::new()).await;
    assert_eq!(outcome.end, CommandEnd::OutputLimit, "{outcome:?}");
    assert!(outcome.truncated);
    assert_eq!(outcome.truncated_stream, Some(OutputStream::Stdout));
    assert!(outcome.combined.len() <= 4096);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn the_cut_stream_is_reported_even_when_stdout_is_longer() -> TestResult {
    let root = dir("budget-stderr")?;
    // Stdout arrives complete and first (the pause keeps the two pipe readers
    // from reordering the frames); stderr is the stream that overflows.
    let mut request = sh(
        "printf 'before-and-longer\\n'; sleep 1; yes y >&2",
        Duration::from_secs(20),
    );
    request.max_output_bytes = 4096;
    let outcome = port(&root)?.run(request, CancelToken::new()).await;
    assert_eq!(outcome.end, CommandEnd::OutputLimit, "{outcome:?}");
    assert_eq!(outcome.stdout, b"before-and-longer\n", "{outcome:?}");
    assert!(outcome.truncated, "{outcome:?}");
    assert_eq!(outcome.truncated_stream, Some(OutputStream::Stderr));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn cancelling_the_token_ends_the_job() -> TestResult {
    let root = dir("cancel")?;
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger.cancel(harw_types::cancel::CancelReason::User);
    });
    let outcome = port(&root)?
        .run(sh("echo up; sleep 30", Duration::from_secs(60)), cancel)
        .await;
    assert_eq!(outcome.end, CommandEnd::Cancelled, "{outcome:?}");
    assert!(outcome.elapsed < Duration::from_secs(15));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn a_relative_directory_and_a_missing_program_fail_cleanly() -> TestResult {
    let root = dir("fail")?;
    let port = port(&root)?;
    let mut relative = sh("true", Duration::from_secs(5));
    relative.cwd = "relative/dir".into();
    let outcome = port.run(relative, CancelToken::new()).await;
    assert!(matches!(outcome.end, CommandEnd::Failed(_)), "{outcome:?}");
    let missing = CommandRequest::new("/nonexistent/program", "/tmp", Duration::from_secs(5));
    let outcome = port.run(missing, CancelToken::new()).await;
    // Through setsid the failure shows as exit 127 (as a shell reports it).
    assert!(
        matches!(outcome.end, CommandEnd::Failed(_)) || outcome.exit_code == 127,
        "{outcome:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_job_has_no_controlling_terminal_and_its_tree_dies_with_it() -> TestResult {
    let root = dir("session")?;
    let port = port(&root)?;
    // A session without controlling terminal: opening /dev/tty must fail.
    let outcome = port
        .run(
            sh(
                "(echo x > /dev/tty) 2>/dev/null && echo tty || echo notty",
                Duration::from_secs(20),
            ),
            CancelToken::new(),
        )
        .await;
    assert_eq!(outcome.stdout, b"notty\n", "{outcome:?}");
    // A grandchild must die with the deadline kill (no orphan in its own session).
    let marker = root.join("grandchild.pid");
    let script = format!("sleep 60 & echo $! > {}; wait", marker.display());
    let outcome = port
        .run(sh(&script, Duration::from_secs(1)), CancelToken::new())
        .await;
    assert_eq!(outcome.end, CommandEnd::TimedOut, "{outcome:?}");
    let pid: i32 = std::fs::read_to_string(&marker)
        .map_err(ctx("marker"))?
        .trim()
        .parse()
        .map_err(|_| TestError::Missing("grandchild pid"))?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists() || is_zombie(pid),
        "grandchild {pid} survived"
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z'))
    })
}

#[tokio::test]
async fn a_started_command_writes_its_output_to_files_and_reports_its_pid() -> TestResult {
    let root = dir("start")?;
    let port = port(&root)?;
    let (out, err) = (root.join("out.log"), root.join("err.log"));
    let mut request = sh(
        "echo to-out; echo to-err >&2; exit 4",
        Duration::from_secs(20),
    );
    request.output = CommandOutput::Files {
        stdout: out.clone(),
        stderr: err.clone(),
    };
    let started = port.start(request).await.map_err(TestError::Unexpected)?;
    assert!(started.pid.is_some(), "{started:?}");
    let outcome = started.done.await;
    assert_eq!(outcome.end, CommandEnd::Exited, "{outcome:?}");
    assert_eq!(outcome.exit_code, 4);
    assert_eq!(std::fs::read(&out).map_err(ctx("out"))?, b"to-out\n");
    assert_eq!(std::fs::read(&err).map_err(ctx("err"))?, b"to-err\n");
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn piped_stdin_and_stdout_are_handed_over_and_stay_out_of_the_store() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let root = dir("pipes")?;
    let port = port(&root)?;
    let mut request = sh(
        "read line; echo got:$line; echo to-err >&2",
        Duration::from_secs(20),
    );
    request.stdin = CommandStdin::Pipe;
    request.output = CommandOutput::StdoutPipe {
        stderr: root.join("err.log"),
    };
    let mut started = port.start(request).await.map_err(TestError::Unexpected)?;
    let mut stdin = started.stdin.take().ok_or(TestError::Missing("stdin"))?;
    let mut stdout = started.stdout.take().ok_or(TestError::Missing("stdout"))?;
    stdin
        .write_all(b"s3cret-password\n")
        .await
        .map_err(ctx("write"))?;
    drop(stdin);
    let mut text = String::new();
    stdout
        .read_to_string(&mut text)
        .await
        .map_err(ctx("read"))?;
    assert_eq!(text, "got:s3cret-password\n");
    let outcome = started.done.await;
    assert_eq!(outcome.end, CommandEnd::Exited, "{outcome:?}");
    assert_eq!(
        std::fs::read(root.join("err.log")).map_err(ctx("err"))?,
        b"to-err\n"
    );
    for entry in walk(&root)? {
        if entry.ends_with("err.log") {
            continue;
        }
        let bytes = std::fs::read(&entry).map_err(ctx("read"))?;
        assert!(
            !String::from_utf8_lossy(&bytes).contains("s3cret-password"),
            "{} keeps the secret",
            entry.display()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn streamed_frames_and_cancel_work_on_a_started_command() -> TestResult {
    let root = dir("stream")?;
    let port = port(&root)?;
    let mut request = sh("echo first >&2; sleep 30", Duration::from_secs(60));
    request.stream = true;
    let mut started = port.start(request).await.map_err(TestError::Unexpected)?;
    let mut frames = started.frames.take().ok_or(TestError::Missing("frames"))?;
    let frame = tokio::time::timeout(Duration::from_secs(10), frames.next())
        .await
        .map_err(|_| TestError::Missing("a frame in time"))?;
    assert_eq!(frame, Some(CommandFrame::Stderr(b"first\n".to_vec())));
    (started.cancel)();
    let outcome = started.done.await;
    assert_eq!(outcome.end, CommandEnd::Cancelled, "{outcome:?}");
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// PL-97 E4: a started command reports a dedicated cgroup exactly when the
/// host executor has a delegated root (it then created and attached
/// `harw-job-<attempt>`); without one it reports none (fail-closed).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn started_command_reports_a_cgroup_only_with_a_delegated_root() -> TestResult {
    let root = dir("attested-cgroup")?;
    let port = port(&root)?;
    let configured = port
        .runtime()
        .coordinator()
        .executor()
        .host_executor()
        .options()
        .cgroup_root
        .clone();
    // Outlives its start, so the delegated-root branch is not a race with
    // the attempt's end.
    let mut request = sh("sleep 5", Duration::from_secs(20));
    request.output = CommandOutput::Files {
        stdout: root.join("out.log"),
        stderr: root.join("err.log"),
    };
    let started = port.start(request).await.map_err(TestError::Unexpected)?;
    match (&configured, &started.cgroup) {
        (None, None) => {}
        (Some(configured), Some(cgroup)) => {
            assert!(!cgroup.attempt_id.is_empty(), "{cgroup:?}");
            assert!(
                configured.ends_with(cgroup.delegated_root.trim_start_matches('/')),
                "{configured:?} {cgroup:?}"
            );
        }
        (configured, cgroup) => {
            return Err(TestError::Unexpected(format!(
                "configured root {configured:?} but attested {cgroup:?}"
            )));
        }
    }
    (started.cancel)();
    let outcome = started.done.await;
    assert_eq!(outcome.end, CommandEnd::Cancelled, "{outcome:?}");
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// A Linux executor that attests every attempt it starts as running in its
/// own cgroup below `/harw.slice` (the fake executor result of the PL-97 E4
/// attestation chain).
#[cfg(target_os = "linux")]
struct AttestingExecutor {
    inner: harw_job::LinuxExecutor,
    ledger: Arc<AttemptCgroups>,
}

#[cfg(target_os = "linux")]
impl Executor for AttestingExecutor {
    type Identity = <harw_job::LinuxExecutor as Executor>::Identity;

    fn start(
        &self,
        spec: &JobSpec,
        ctx: &harw_job_runtime::coordinator::AttemptContext,
    ) -> Result<harw_job_runtime::coordinator::StartedAttempt<Self::Identity>, harw_job::RuntimeError>
    {
        let started = self.inner.start(spec, ctx)?;
        let observation = started
            .identity
            .as_ref()
            .and_then(|identity| self.inner.observed_cgroup(ctx, identity));
        self.ledger.record(
            ctx.attempt_id.as_str(),
            "/harw.slice".to_owned(),
            observation,
        );
        Ok(started)
    }

    fn probe(
        &self,
        identity: &Self::Identity,
    ) -> Result<harw_job_runtime::coordinator::Probe, harw_job::RuntimeError> {
        self.inner.probe(identity)
    }

    fn reattach(
        &self,
        identity: &Self::Identity,
        ctx: &harw_job_runtime::coordinator::AttemptContext,
    ) -> Result<harw_job_runtime::coordinator::AttemptRun, harw_job::RuntimeError> {
        self.inner.reattach(identity, ctx)
    }

    fn recorded_exit(
        &self,
        ctx: &harw_job_runtime::coordinator::AttemptContext,
    ) -> Option<ExitOutcome> {
        self.inner.recorded_exit(ctx)
    }

    fn finished(&self, ctx: &harw_job_runtime::coordinator::AttemptContext) {
        self.inner.finished(ctx);
    }
}

/// PL-97 E4: `start` hands over exactly the attestation of the attempt it
/// started, also for a command that exits at once, and leaves the others.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn start_hands_over_the_attestation_of_its_own_attempt() -> TestResult {
    let root = dir("attestation-chain")?;
    let ledger = Arc::new(AttemptCgroups::default());
    ledger.record("other-e1", "/other.slice".to_owned(), None);
    let inner = harw_job::LinuxExecutor::new(harw_job::LinuxExecutorOptions {
        new_session: true,
        ..harw_job::LinuxExecutorOptions::default()
    })
    .map_err(|error| TestError::Unexpected(error.to_string()))?;
    let store = FsJobRecordStore::create_ambient(&root.join("state"))
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
    let runtime = JobRuntime::builder()
        .store(store)
        .executor(AttestingExecutor {
            inner,
            ledger: Arc::clone(&ledger),
        })
        .workspace_root("/")
        .build()
        .map_err(|error| TestError::Unexpected(error.to_string()))?;
    let port = JobCommandPort::with_attestations(runtime, Arc::clone(&ledger));
    let mut request = sh("exit 0", Duration::from_secs(20));
    request.output = CommandOutput::Files {
        stdout: root.join("out.log"),
        stderr: root.join("err.log"),
    };
    let started = port.start(request).await.map_err(TestError::Unexpected)?;
    let cgroup = started
        .cgroup
        .clone()
        .ok_or(TestError::Missing("attestation"))?;
    assert_eq!(cgroup.delegated_root, "/harw.slice");
    assert_ne!(cgroup.attempt_id, "other-e1");
    assert_eq!(
        ledger.take(cgroup.attempt_id.as_str()),
        None,
        "collected once"
    );
    assert_eq!(ledger.len(), 1, "another attempt's attestation stays");
    let outcome = started.done.await;
    assert_eq!(outcome.end, CommandEnd::Exited, "{outcome:?}");
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
