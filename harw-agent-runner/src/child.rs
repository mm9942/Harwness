//! `--child <id> --child-protocol stdio`: this process is one child agent of
//! a compiled parent (`docs/adr/0001-agent-compiler.md`).
//!
//! # Description
//! [`run_child`] drives the named agent's own `harwness_sdk::Session`,
//! translating its live events, approvals and result into
//! `harwness.agent-child/v2` frames (`crate::child_protocol`) written to
//! stdout, and applying the parent's `Task`/`Message`/`Answer`/`Cancel`/
//! `Budget`/`Mode`/`Rights` frames read from stdin. stderr carries logs only
//! — never a protocol frame.
//!
//! The counterpart that starts this process and speaks the other end of the
//! protocol is `crate::job_child_backend::JobChildBackend`.
//!
//! # Rights
//! A child's effective rights are `child manifest ∩ this process's own
//! flags ∩ the parent's Rights frame(s)` ([`own_ceiling`], then
//! [`effective_child_rights`], both built on
//! `harw_runtime::embedded::EffectiveRights::{narrowed_by, intersect}`).
//! This only ever narrows: a parent can restrict a child further than its
//! manifest, never grant it more, and several `Rights` frames before the
//! `Task` narrow each other ([`narrow_rights`]). Automatic approval
//! (`full_access`) is the one right the child's own command line never
//! carries (a job child is started without `--full-access`), so the ceiling
//! allows it and only the parent's grant switches it on; when effective, the
//! child's session runs with `ApprovalPolicy::FullAccess` instead of relaying
//! approvals.
//!
//! # Continuation
//! A turn the budget ends (`TurnStatus::Cancelled { reason: "budget" }`)
//! reports `BudgetExhausted` with its SDK session id as the `Result` frame's
//! `continuation`. A later `Task` naming that token in `continue_from`
//! resumes the stored session (`Harwness::resume`, same `HARW_HOME`) instead
//! of starting a fresh one.
//!
//! # Frame size
//! stdin is read through `crate::child_protocol::FrameReader`, bounded by
//! `MAX_FRAME_BYTES`: an oversized (or non-UTF-8) frame is answered with an
//! `Error` frame and the process exits with a failure, without a `Result`.
//!
//! # Testability
//! The pure translation ([`translate_event`], [`translate_turn_report`],
//! [`narrow_rights`]) is factored out of the stdio loop so it can be
//! exercised against a real (but offline) `harwness_sdk::Session` without a
//! child process, a parent, or a bundle on disk — see the tests below.

use std::collections::BTreeSet;
use std::future::{Future as _, poll_fn};
use std::pin::pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use harw_agent_dsl::ir_v2::{Budget, Permissions};
use harw_runtime::embedded::{EffectiveRights, RightsFlags};
use harw_types::cancel::{CancelReason, CancelToken};
#[cfg(test)]
use harwness_sdk::Harwness;
use harwness_sdk::{
    ApprovalHandler, ApprovalPolicy, ApprovalRequest, BoxFuture, Decision, FinishStatus, SdkEvent,
    TurnReport, TurnStatus,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::child_protocol::{
    ChildResultStatus, ChildRights, ChildToParent, ChildUsage, FrameReadError, FrameReader,
    PROTOCOL_VERSION, ParentToChild, decode_line, encode_line,
};
use crate::context::RunnerContext;

/// The child's stdin as a bounded frame reader.
type StdinFrames<R> = FrameReader<BufReader<R>>;

#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
type ModelReplies = Option<Arc<crate::worker_model::WorkerModelClient>>;
#[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
type ModelReplies = ();

/// Runs this process as the child named `agent_id` in `ctx`'s bundle,
/// speaking `harwness.agent-child/v2` over stdio.
///
/// # Returns
/// `ExitCode::SUCCESS` after a regular `Result` frame (whatever its
/// [`ChildResultStatus`]) or a clean `Cancel`/stdin close; `ExitCode::FAILURE`
/// if `agent_id` is not in the bundle, the runtime cannot start, or the
/// session cannot be built.
#[must_use]
pub fn run_child(ctx: RunnerContext, agent_id: &str) -> ExitCode {
    let agent_id = agent_id.to_owned();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("harw-agent-runner: child runtime failed to start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run_child_transport(ctx, agent_id));
    // tokio's stdin reads on a blocking thread that cannot be cancelled; a
    // plain drop would wait for it (i.e. for the parent to close stdin).
    runtime.shutdown_background();
    code
}

async fn run_child_transport(ctx: RunnerContext, agent_id: String) -> ExitCode {
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    if ctx.args.child_protocol.as_deref() == Some(crate::brokered_child::BOOTSTRAP_PROTOCOL) {
        return run_brokered_worker(ctx, agent_id).await;
    }
    if ctx.args.child_protocol.as_deref() != Some("stdio") {
        eprintln!("harw-agent-runner: unsupported child transport");
        return ExitCode::FAILURE;
    }
    run_child_async(
        ctx,
        agent_id,
        tokio::io::stdin(),
        tokio::io::stdout(),
        false,
        None,
    )
    .await
}

#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
async fn run_brokered_worker(mut ctx: RunnerContext, agent_id: String) -> ExitCode {
    use harw_runtime::deployment::{TransportProfile, worker_mount::MountedWorkerIpc};

    let required = ctx.configured_transport == Some(TransportProfile::LocalBroker);
    let result = async {
        if required {
            harw_node_transport::workload_ipc::verify_worker_isolation()?;
        }
        crate::brokered_child::child_stream().await
    }
    .await;
    let refused = |error: &dyn std::fmt::Display| {
        eprintln!("harw-agent-runner: worker broker setup: {error}");
        ExitCode::FAILURE
    };
    let stream = match result {
        Ok(stream) => stream,
        Err(error) => return refused(&error),
    };
    if required {
        let link = match stream.into_isolated_owner_link() {
            Ok(link) => link,
            Err(error) => return refused(&error),
        };
        let mounted = match MountedWorkerIpc::receive(
            link,
            *ctx.agent.digest(),
            &agent_id,
            crate::brokered_child::SETUP_TIMEOUT,
        )
        .await
        {
            Ok(mounted) => mounted,
            Err(error) => return refused(&error),
        };
        let agent = match ctx
            .agent
            .as_ref()
            .clone()
            .with_worker_mount(mounted.evidence())
        {
            Ok(agent) => agent,
            Err(error) => return refused(&error),
        };
        ctx.agent = Arc::new(agent);
        let cancellation = mounted.cancellation();
        let (read, write) = tokio::io::split(mounted);
        run_child_async(ctx, agent_id, read, write, true, Some(cancellation)).await
    } else {
        let (read, write) = tokio::io::split(stream);
        run_child_async(ctx, agent_id, read, write, true, None).await
    }
}

async fn run_child_async(
    mut ctx: RunnerContext,
    agent_id: String,
    input: impl AsyncRead + Unpin + Send + 'static,
    output: impl AsyncWrite + Unpin + Send + 'static,
    wait_for_handoff: bool,
    mount_cancellation: Option<CancelToken>,
) -> ExitCode {
    let Some(child_ir) = ctx.agent.agent_ir(&agent_id).cloned() else {
        eprintln!("harw-agent-runner: unknown child agent id '{agent_id}' in this bundle");
        return ExitCode::FAILURE;
    };

    if let Err(error) = crate::require_standalone_role(&child_ir) {
        eprintln!("harw-agent-runner: {error}");
        return ExitCode::FAILURE;
    }

    // A separately enrolled worker enters its own artifact only through
    // its authenticated mount. Plain stdio must always select a child.
    let mounted_root = mount_cancellation.is_some() && agent_id == ctx.agent.root_id();
    if !wait_for_handoff && (agent_id == ctx.agent.root_id()
        || crate::job_child_backend::requires_isolated_launch(&child_ir.requirements))
    {
        eprintln!("harw-agent-runner: invalid self assignment or missing isolation");
        return ExitCode::FAILURE;
    }
    let mut assigned = None;
    let stdout = tokio::io::BufWriter::new(output);
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<ChildToParent>();
    let writer = tokio::spawn(run_writer(stdout, outbound_rx));

    if outbound_tx
        .send(ChildToParent::Hello {
            agent_id: agent_id.clone(),
            protocol: PROTOCOL_VERSION.to_owned(),
            digest: ctx.agent.digest().to_string(),
        })
        .is_err()
    {
        eprintln!("harw-agent-runner: child writer died before hello");
        return ExitCode::FAILURE;
    }

    let mut stdin = FrameReader::new(BufReader::new(input));
    let mut parent_rights: Option<ChildRights> = None;
    let mut budget: Option<Budget> = None;
    let mut mode = harwness_sdk::Mode::Plan;
    let mut mode_received = false;
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    let mut model_replies: ModelReplies = None;
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    let mut project_offered = false;
    #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
    let model_replies: ModelReplies = ();

    // The first `Task` starts the run; `Rights`/`Budget`/`Mode` may arrive
    // before it and are applied once the session exists. `Cancel` or a
    // closed stdin before any `Task` ends this process cleanly — there is
    // nothing to report a result for.
    let (task, context, continue_from) = loop {
        let line = match stdin.next_frame().await {
            Ok(Some(line)) => line,
            Ok(None) => return ExitCode::SUCCESS,
            Err(FrameReadError::Io(error)) => {
                eprintln!("harw-agent-runner: failed reading stdin: {error}");
                return ExitCode::FAILURE;
            }
            Err(error) => {
                // Oversized or non-UTF-8: the stream is out of sync, so
                // report it once and stop instead of guessing where the next
                // frame starts.
                return fail_with(outbound_tx, writer, error.to_string()).await;
            }
        };
        match decode_line::<ParentToChild>(&line) {
            Ok(ParentToChild::Assignment {
                digest, path, onward_write, onward_edit, onward_process,
            }) => {
                if wait_for_handoff || assigned.is_some() || parent_rights.is_some()
                    || digest != ctx.agent.digest().to_string()
                {
                    return fail_with(outbound_tx, writer, "invalid assignment frame".into()).await;
                }
                match ctx.agent.replay_assignment(&path, &agent_id) {
                    Ok(agent) => {
                        let mut grants = BTreeSet::new();
                        for (name, enabled) in [
                            ("fs.write", onward_write),
                            ("fs.edit", onward_edit),
                            ("shell.exec", onward_process),
                        ] {
                            if enabled {
                                if !agent.may_pass_tool(name) {
                                    return fail_with(outbound_tx, writer,
                                        "assignment exceeds child relay ceiling".into()).await;
                                }
                                grants.insert(name.to_owned());
                            }
                        }
                        assigned = Some((agent, grants));
                    }
                    Err(error) => return fail_with(outbound_tx, writer, error.to_string()).await,
                }
            }
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            Ok(ParentToChild::ProjectSnapshot { offer }) => {
                if mount_cancellation.is_none() || project_offered || model_replies.is_some() {
                    return fail_with(
                        outbound_tx,
                        writer,
                        "unexpected worker project offer".to_owned(),
                    )
                    .await;
                }
                if let Err(error) = ctx.agent.install_worker_project(offer) {
                    return fail_with(outbound_tx, writer, error.to_string()).await;
                }
                project_offered = true;
            }
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            Ok(ParentToChild::ReadProjectFile { path }) => {
                let Some(attempt) = mount_cancellation.as_ref().filter(|_| project_offered) else {
                    return fail_with(
                        outbound_tx,
                        writer,
                        "project read requires the exact mounted worker".to_owned(),
                    )
                    .await;
                };
                let Some(parent) = parent_rights.as_ref() else {
                    return fail_with(
                        outbound_tx,
                        writer,
                        "Rights must precede project read".to_owned(),
                    )
                    .await;
                };
                let rights = effective_child_rights(
                    own_ceiling(&child_ir.permissions, &ctx.args.flags),
                    parent,
                    budget.as_ref(),
                );
                if rights.budget.as_ref().and_then(|b| b.max_tool_calls) == Some(0) {
                    return fail_with(
                        outbound_tx,
                        writer,
                        "project read has no remaining tool budget".to_owned(),
                    )
                    .await;
                }
                if !mounted_root {
                    return fail_with(outbound_tx, writer, "missing worker mount".into()).await;
                }
                let agent = ctx.agent.as_ref().clone().with_rights(rights);
                return run_project_read(&agent, &path, attempt, &mut stdin, outbound_tx, writer)
                    .await;
            }
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            Ok(ParentToChild::TextModelV1) => {
                let Some(attempt) = mount_cancellation
                    .as_ref()
                    .filter(|_| model_replies.is_none() && !project_offered)
                else {
                    return fail_with(
                        outbound_tx,
                        writer,
                        "unexpected worker model export".to_owned(),
                    )
                    .await;
                };
                let client = Arc::new(crate::worker_model::WorkerModelClient::new(
                    outbound_tx.clone(),
                    attempt.clone(),
                ));
                if let Err(error) = ctx.agent.install_worker_model(client.clone()) {
                    return fail_with(outbound_tx, writer, error.to_string()).await;
                }
                model_replies = Some(client);
            }
            Ok(ParentToChild::Task {
                task,
                context,
                continue_from,
            }) => {
                if parent_rights.is_none() {
                    return fail_with(outbound_tx, writer, "Rights must precede Task".to_owned())
                        .await;
                }
                if !wait_for_handoff && !mode_received {
                    return fail_with(outbound_tx, writer, "Mode must precede assigned Task".into()).await;
                }
                break (task, context, continue_from);
            }
            Ok(ParentToChild::Rights {
                rights: from_parent,
            }) => {
                // Several frames only ever narrow each other.
                parent_rights = Some(match parent_rights.take() {
                    Some(previous) => narrow_rights(&previous, &from_parent),
                    None => from_parent,
                });
            }
            Ok(ParentToChild::Cancel) => return ExitCode::SUCCESS,
            Ok(ParentToChild::Budget {
                max_tokens,
                max_tool_calls,
                max_wall_time_ms,
            }) => {
                let mut next = budget.take().unwrap_or_default();
                next.max_tokens = min_limit(next.max_tokens, max_tokens);
                next.max_tool_calls = min_limit(
                    next.max_tool_calls,
                    max_tool_calls.map(|v| u32::try_from(v).unwrap_or(u32::MAX)),
                );
                next.max_wall_secs =
                    min_limit(next.max_wall_secs, max_wall_time_ms.map(|v| v / 1_000));
                budget = Some(next);
            }
            Ok(ParentToChild::Mode { mode: next }) => {
                if mode_received {
                    return fail_with(outbound_tx, writer, "duplicate Mode".into()).await;
                }
                mode_received = true;
                mode = match next {
                    crate::child_protocol::ChildMode::Plan => harwness_sdk::Mode::Plan,
                    crate::child_protocol::ChildMode::Live => harwness_sdk::Mode::Work,
                };
            }
            Ok(_) => return fail_with(outbound_tx, writer, "unexpected frame before Task".into()).await,
            Err(error) => return fail_with(outbound_tx, writer, error.to_string()).await,
        }
    };
    // `parent_rights` is always `Some` here: the loop refuses a `Task`
    // before any `Rights` frame.
    let Some(parent_rights) = parent_rights else {
        return fail_with(outbound_tx, writer, "Rights must precede Task".to_owned()).await;
    };
    let rights = effective_child_rights(
        own_ceiling(&child_ir.permissions, &ctx.args.flags),
        &parent_rights,
        budget.as_ref(),
    );
    let mut relay = BTreeSet::new();
    let selected = if mounted_root {
        ctx.agent.as_ref().clone()
    } else if wait_for_handoff {
        match ctx.agent.for_agent(&agent_id) {
            Ok(agent) => agent,
            Err(error) => return fail_with(outbound_tx, writer, error.to_string()).await,
        }
    } else if let Some((agent, grants)) = assigned {
        if !grants.is_empty() && !matches!(mode, harwness_sdk::Mode::Work) {
            return fail_with(outbound_tx, writer, "relay requires live mode".into()).await;
        }
        relay = grants;
        agent
    } else {
        return fail_with(outbound_tx, writer, "missing child assignment".into()).await;
    };
    let mut selected = selected.with_assignment_tools(rights, &relay);
    if !matches!(mode, harwness_sdk::Mode::Work) {
        selected = selected.with_flags(&RightsFlags { read_only: true, ..RightsFlags::default() });
    }
    ctx.agent = Arc::new(selected);
    let auto_approve = ctx.agent.rights().full_access;
    let approvals = Arc::new(RelayApprovals::new(outbound_tx.clone()));
    let (turn_done, done) = oneshot::channel();
    let (reader_started, started) = oneshot::channel();
    let (legacy_cancel, legacy_ready) = oneshot::channel();
    let mounted = mount_cancellation.is_some();
    // The mounted reader owns the input during construction as well as the
    // turn. Its first poll consumes any already buffered Cancel or EOF before
    // allowing construction to start.
    let reader = {
        let outbound = outbound_tx.clone();
        let approvals = Arc::clone(&approvals);
        tokio::spawn(async move {
            let cancellation = match mount_cancellation {
                Some(token) => ChildCancellation::Mounted(token),
                None => match legacy_ready.await {
                    Ok(handle) => ChildCancellation::Legacy(handle),
                    Err(_) => return (false, stdin),
                },
            };
            let broken = supervise_controls(
                &mut stdin,
                approvals,
                cancellation,
                outbound,
                reader_started,
                done,
                model_replies,
            )
            .await;
            (broken, stdin)
        })
    };

    let result = async {
        if mounted {
            started
                .await
                .map_err(|_| "worker control reader failed before startup".to_owned())?;
        }
        let build = move || {
            ctx.builder()
                .and_then(|builder| {
                    let builder = builder.mode(mode).approval_handler_arc(approvals);
                    let builder = if auto_approve {
                        builder.approval_policy(ApprovalPolicy::FullAccess)
                    } else {
                        builder
                    };
                    builder.build().map_err(crate::error::RunnerError::from)
                })
                .map_err(|error| format!("failed to build the child session: {error}"))
        };
        let (harwness, mut session) = if mounted {
            if continue_from.is_some() {
                return Err("isolated worker has no persistent continuation store".to_owned());
            }
            // SDK/runtime constructors can block. Control I/O must continue
            // independently, including on a current-thread async executor.
            tokio::task::spawn_blocking(move || {
                let harwness = build()?;
                let session = harwness
                    .session()
                    .map_err(|error| format!("failed to start the child session: {error}"))?;
                Ok::<_, String>((harwness, session))
            })
            .await
            .map_err(|error| format!("worker construction failed: {error}"))??
        } else {
            let harwness = build()?;
            let opened = match continue_from.as_deref() {
                Some(token) => match token.parse::<harwness_sdk::SessionId>() {
                    Ok(id) => harwness.resume(&id).await,
                    Err(error) => Err(error),
                },
                None => harwness.session(),
            };
            let session = opened.map_err(|error| {
                let action = if continue_from.is_some() {
                    "resume"
                } else {
                    "start"
                };
                format!("failed to {action} the child session: {error}")
            })?;
            let _ = legacy_cancel.send(session.cancel_handle());
            (harwness, session)
        };

        let mut events = session.events();
        let event_forwarder = {
            let outbound = outbound_tx.clone();
            tokio::spawn(async move {
                while let Some(event) = events.next().await {
                    if outbound
                        .send(ChildToParent::Event {
                            sdk_event: translate_event(&event),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        };
        let turn_text = match context {
            Some(context) => format!("{task}\n\n{context}"),
            None => task,
        };
        let result = session.send(turn_text).await;
        event_forwarder.abort();
        let _ = event_forwarder.await;
        drop(session);
        drop(harwness);
        Ok::<_, String>(result)
    }
    .await;
    let _ = turn_done.send(());
    // The reader has relinquished the stream without losing buffered bytes.
    let Ok((protocol_broken, mut stdin)) = reader.await else {
        return fail_with(
            outbound_tx,
            writer,
            "child protocol reader failed".to_owned(),
        )
        .await;
    };
    if protocol_broken {
        drop(outbound_tx);
        let _ = writer.await;
        return ExitCode::FAILURE;
    }

    let frame = match result {
        Ok(Ok(report)) => translate_turn_report(&report),
        Err(error) => return fail_with(outbound_tx, writer, error).await,
        Ok(Err(error)) => ChildToParent::Result {
            status: ChildResultStatus::Failed,
            text: Some(error.to_string()),
            usage: ChildUsage::default(),
            continuation: None,
        },
    };
    let _ = outbound_tx.send(frame);
    drop(outbound_tx);
    let _ = writer.await;
    if wait_for_handoff {
        // Closing the parent side acknowledges a locally admitted result.
        // The peer process stays live until it can be checked at handoff.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(8), stdin.next_frame()).await;
    }
    ExitCode::SUCCESS
}

#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
async fn run_project_read(
    agent: &harw_runtime::EmbeddedAgent,
    path: &str,
    attempt: &CancelToken,
    stdin: &mut StdinFrames<impl AsyncRead + Unpin>,
    outbound: mpsc::UnboundedSender<ChildToParent>,
    writer: tokio::task::JoinHandle<()>,
) -> ExitCode {
    let result = tokio::select! {
        biased;
        _ = stdin.next_frame() => {
            attempt.cancel(CancelReason::LeaseLost);
            return ExitCode::FAILURE;
        }
        result = agent.read_worker_project_text(path) => result,
    };
    let text = match result {
        Ok(text) => text,
        Err(error) => return fail_with(outbound, writer, error.to_string()).await,
    };
    let _ = outbound.send(ChildToParent::Result {
        status: ChildResultStatus::Completed,
        text: Some(text),
        usage: ChildUsage {
            tool_calls: 1,
            ..ChildUsage::default()
        },
        continuation: None,
    });
    drop(outbound);
    let _ = writer.await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(8), stdin.next_frame()).await;
    ExitCode::SUCCESS
}

/// Sends one `Error` frame, lets the writer flush it, and returns
/// `ExitCode::FAILURE` — the child's single way out once it cannot produce a
/// `Result`.
async fn fail_with(
    outbound: mpsc::UnboundedSender<ChildToParent>,
    writer: tokio::task::JoinHandle<()>,
    message: String,
) -> ExitCode {
    eprintln!("harw-agent-runner: {message}");
    let _ = outbound.send(ChildToParent::Error { message });
    drop(outbound);
    let _ = writer.await;
    ExitCode::FAILURE
}

enum ChildCancellation {
    Mounted(CancelToken),
    Legacy(harwness_sdk::CancelHandle),
}

impl ChildCancellation {
    fn cancel(&self, reason: CancelReason) {
        match self {
            Self::Mounted(token) => token.cancel(reason),
            Self::Legacy(handle) => {
                handle.cancel();
            }
        }
    }
}

async fn supervise_controls(
    stdin: &mut StdinFrames<impl AsyncRead + Unpin>,
    approvals: Arc<RelayApprovals>,
    cancellation: ChildCancellation,
    outbound: mpsc::UnboundedSender<ChildToParent>,
    started: oneshot::Sender<()>,
    done: oneshot::Receiver<()>,
    model_replies: ModelReplies,
) -> bool {
    let mut read = pin!(run_reader(
        stdin,
        approvals,
        cancellation,
        outbound,
        model_replies
    ));
    let initial_poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
    let _ = started.send(());
    match initial_poll {
        Poll::Ready(broken) => broken,
        Poll::Pending => tokio::select! {
            biased;
            broken = read => broken,
            _ = done => false,
        },
    }
}

/// Drains the rest of `stdin` for `Answer`/`Cancel` frames that arrive while
/// the turn runs, resolving pending approvals and cancelling the session.
///
/// # Returns
/// `true` if it stopped on a protocol violation (oversized, non-UTF-8,
/// malformed or unsupported frame), after sending an `Error` frame and
/// cancelling the turn; `false` on `Cancel` or a closed/failed stdin.
async fn run_reader(
    stdin: &mut StdinFrames<impl AsyncRead + Unpin>,
    approvals: Arc<RelayApprovals>,
    cancel: ChildCancellation,
    outbound: mpsc::UnboundedSender<ChildToParent>,
    model_replies: ModelReplies,
) -> bool {
    #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
    let _ = model_replies;
    loop {
        let message = match stdin.next_frame().await {
            Ok(Some(line)) => match decode_line::<ParentToChild>(&line) {
                Ok(ParentToChild::Answer { question_id, text }) => {
                    approvals.resolve(&question_id, text);
                    continue;
                }
                #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
                Ok(ParentToChild::ModelReply { number, reply }) => {
                    if model_replies
                        .as_ref()
                        .is_some_and(|client| client.reply(number, reply).is_ok())
                    {
                        continue;
                    }
                    "unexpected worker model reply; child cancelled".to_owned()
                }
                Ok(ParentToChild::Cancel) => {
                    cancel.cancel(CancelReason::Parent);
                    return false;
                }
                Ok(_) | Err(_) => {
                    "unsupported or malformed mid-turn control frame; child cancelled".to_owned()
                }
            },
            Ok(None) | Err(FrameReadError::Io(_)) => {
                cancel.cancel(CancelReason::LeaseLost);
                return false;
            }
            Err(error) => format!("{error}; child cancelled"),
        };
        let _ = outbound.send(ChildToParent::Error { message });
        cancel.cancel(CancelReason::LeaseLost);
        return true;
    }
}

/// Writes every frame it receives as one protocol line to `stdout`, flushing
/// after each — the parent must see a `Question`/`ApprovalRequest` before it
/// can answer it.
async fn run_writer(
    mut stdout: impl AsyncWrite + Unpin,
    mut inbound: mpsc::UnboundedReceiver<ChildToParent>,
) {
    while let Some(frame) = inbound.recv().await {
        let Ok(line) = encode_line(&frame) else {
            continue;
        };
        if stdout.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if stdout.flush().await.is_err() {
            break;
        }
    }
}

fn min_limit<T: Ord>(left: Option<T>, right: Option<T>) -> Option<T> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// This process's own ceiling for the child: its manifest narrowed by the
/// command-line flags (`--deny-tool`, `--no-network`, `--read-only`,
/// `--max-tokens`).
///
/// `full_access` is taken from the manifest ceiling (`true`), not from the
/// own flags: a job child is never started with `--full-access`, so ANDing
/// that flag in here would make the parent's grant unreachable. Whether
/// automatic approval is effective is decided by the parent's `Rights`
/// frame in [`effective_child_rights`] — never wider than the parent.
fn own_ceiling(permissions: &Permissions, flags: &RightsFlags) -> EffectiveRights {
    let flags = RightsFlags {
        full_access: true,
        ..flags.clone()
    };
    EffectiveRights::from_manifest(permissions).narrowed_by(&flags)
}

/// `ceiling ∩ from_parent`, with `budget` (the parent's `Budget` frames) as
/// the parent's resource limits: sets intersect, every boolean — including
/// `full_access` — is AND'd, and each budget limit takes the stricter value
/// (`EffectiveRights::intersect`).
fn effective_child_rights(
    ceiling: EffectiveRights,
    from_parent: &ChildRights,
    budget: Option<&Budget>,
) -> EffectiveRights {
    ceiling.intersect(&EffectiveRights {
        tools: from_parent.tools.clone(),
        network_hosts: from_parent.network_hosts.clone(),
        network_open: from_parent.network_open,
        write: from_parent.write,
        shell: from_parent.shell,
        host: from_parent.host,
        full_access: from_parent.full_access,
        budget: budget.cloned(),
    })
}

/// `min(previous, next)` over two parent `Rights` frames: tools/hosts
/// intersect, every boolean right is AND'd. A later frame can only narrow.
fn narrow_rights(manifest: &ChildRights, from_parent: &ChildRights) -> ChildRights {
    ChildRights {
        tools: manifest
            .tools
            .intersection(&from_parent.tools)
            .cloned()
            .collect(),
        network_hosts: manifest
            .network_hosts
            .intersection(&from_parent.network_hosts)
            .cloned()
            .collect(),
        network_open: manifest.network_open && from_parent.network_open,
        write: manifest.write && from_parent.write,
        shell: manifest.shell && from_parent.shell,
        host: manifest.host && from_parent.host,
        full_access: manifest.full_access && from_parent.full_access,
    }
}

/// Translates one live [`SdkEvent`] into the JSON `crate::child_protocol`
/// carries as `Event.sdk_event`. Pure and side-effect free.
///
/// # Description
/// `harwness_sdk::SdkEvent` does not implement `Serialize` (it is
/// `#[non_exhaustive]` and stays that way on purpose), so this is a manual,
/// explicit mapping rather than a derive — every variant produces a small
/// JSON object tagged by `"kind"`.
pub(crate) fn translate_event(event: &SdkEvent) -> serde_json::Value {
    fn source_json(source: &harwness_sdk::EventSource) -> serde_json::Value {
        serde_json::json!({
            "session_id": source.session_id.to_string(),
            "parent": source.parent.as_ref().map(ToString::to_string),
            "role": source.role,
        })
    }
    match event {
        SdkEvent::TurnStarted { source, turn_id } => serde_json::json!({
            "kind": "turn_started", "source": source_json(source), "turn_id": turn_id,
        }),
        SdkEvent::TextDelta { source, text } => serde_json::json!({
            "kind": "text_delta", "source": source_json(source), "text": text,
        }),
        SdkEvent::ReasoningDelta { source, text } => serde_json::json!({
            "kind": "reasoning_delta", "source": source_json(source), "text": text,
        }),
        SdkEvent::Message {
            source,
            text,
            final_answer,
        } => serde_json::json!({
            "kind": "message", "source": source_json(source), "text": text,
            "final_answer": final_answer,
        }),
        SdkEvent::ToolCall {
            source,
            call_id,
            tool,
            arguments,
        } => serde_json::json!({
            "kind": "tool_call", "source": source_json(source), "call_id": call_id,
            "tool": tool, "arguments": arguments,
        }),
        SdkEvent::ToolResult {
            source,
            call_id,
            output,
            duration,
        } => serde_json::json!({
            "kind": "tool_result", "source": source_json(source), "call_id": call_id,
            "success": output.is_success(), "duration_ms": duration.as_millis() as u64,
        }),
        SdkEvent::ChildSpawned {
            source,
            child,
            role,
            task,
        } => serde_json::json!({
            "kind": "child_spawned", "source": source_json(source), "child": child.to_string(),
            "role": role, "task": task,
        }),
        SdkEvent::ChildCompleted {
            source,
            child,
            outcome,
            duration,
        } => serde_json::json!({
            "kind": "child_completed", "source": source_json(source), "child": child.to_string(),
            "outcome": outcome, "duration_ms": duration.as_millis() as u64,
        }),
        SdkEvent::Usage {
            source,
            round,
            turn_total,
            final_round,
        } => serde_json::json!({
            "kind": "usage", "source": source_json(source),
            "round_tokens": round.total(), "turn_total_tokens": turn_total.total(),
            "final_round": final_round,
        }),
        SdkEvent::Context {
            source,
            used_tokens,
            window_tokens,
        } => serde_json::json!({
            "kind": "context", "source": source_json(source), "used_tokens": used_tokens,
            "window_tokens": window_tokens,
        }),
        SdkEvent::Error {
            source,
            message,
            retryable,
        } => serde_json::json!({
            "kind": "error", "source": source_json(source), "message": message,
            "retryable": retryable,
        }),
        SdkEvent::Finished {
            source,
            status,
            usage,
        } => serde_json::json!({
            "kind": "finished", "source": source_json(source),
            "status": matches!(status, FinishStatus::Completed).then_some("completed").unwrap_or("aborted"),
            "usage_tokens": usage.as_ref().map(harwness_sdk::Usage::total),
        }),
        SdkEvent::Lagged { skipped } => serde_json::json!({
            "kind": "lagged", "skipped": skipped,
        }),
        // `SdkEvent` is `#[non_exhaustive]`: a later SDK version's new
        // variant still becomes a valid (if uninformative) JSON frame,
        // matching `iface::cli`/`iface::http`'s equivalent translators.
        _ => serde_json::json!({"kind": "unknown"}),
    }
}

/// Translates a completed [`TurnReport`] into the child's `Result` frame.
/// Pure and side-effect free.
///
/// A turn the budget cancelled becomes `BudgetExhausted` and carries the
/// session id as its `continuation` token (see the module doc); every other
/// end carries none.
pub(crate) fn translate_turn_report(report: &TurnReport) -> ChildToParent {
    let status = match &report.status {
        TurnStatus::Completed => ChildResultStatus::Completed,
        TurnStatus::Cancelled { reason } if reason == "budget" => {
            ChildResultStatus::BudgetExhausted
        }
        TurnStatus::Cancelled { .. } => ChildResultStatus::Cancelled,
        TurnStatus::Truncated | TurnStatus::Refused { .. } | TurnStatus::Failed { .. } => {
            ChildResultStatus::Failed
        }
        // `TurnStatus` is `#[non_exhaustive]`; treat anything future as the
        // same conservative outcome as the other named failure variants
        // above, consistent with `iface::mcp`'s equivalent match.
        _ => ChildResultStatus::Failed,
    };
    let continuation =
        (status == ChildResultStatus::BudgetExhausted).then(|| report.session_id.to_string());
    ChildToParent::Result {
        status,
        text: report.text.clone(),
        continuation,
        usage: ChildUsage {
            input_tokens: report.usage.input_tokens,
            output_tokens: report.usage.output_tokens,
            cached_input_tokens: report.usage.cached_tokens.unwrap_or(0),
            tool_calls: u64::from(report.tool_calls),
            wall_time_ms: 0,
        },
    }
}

/// Bridges `harwness_sdk::ApprovalHandler` to the protocol: every held tool
/// call becomes an `ApprovalRequest` frame, resolved by a matching `Answer`.
struct RelayApprovals {
    outbound: mpsc::UnboundedSender<ChildToParent>,
    pending: Mutex<std::collections::HashMap<String, oneshot::Sender<Decision>>>,
    next_id: AtomicU64,
}

impl RelayApprovals {
    fn new(outbound: mpsc::UnboundedSender<ChildToParent>) -> Self {
        Self {
            outbound,
            pending: Mutex::new(std::collections::HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    /// Resolves a pending approval by id. `text == "approve"` approves;
    /// anything else denies with `text` as the reason (the convention
    /// documented on `ParentToChild::Answer`).
    fn resolve(&self, id: &str, text: String) {
        let sender = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        if let Some(sender) = sender {
            let decision = if text == "approve" {
                Decision::Approve
            } else {
                Decision::deny(text)
            };
            let _ = sender.send(decision);
        }
    }
}

impl ApprovalHandler for RelayApprovals {
    fn decide<'a>(&'a self, request: &'a ApprovalRequest) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            let Some(args_summary) = approval_arguments(&request.arguments) else {
                return Decision::deny("arguments too large to be shown for approval");
            };
            let id = format!("appr-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            let (tx, rx) = oneshot::channel();
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id.clone(), tx);
            let sent = self.outbound.send(ChildToParent::ApprovalRequest {
                id: id.clone(),
                tool: request.tool.clone(),
                args_summary,
            });
            if sent.is_err() {
                return Decision::deny("parent channel closed");
            }
            rx.await
                .unwrap_or_else(|_| Decision::deny("parent closed without answering"))
        })
    }
}

/// The complete arguments of a tool call for the approver, or `None` when
/// they are too large to relay. They are never cut: the approver would decide
/// about a call whose end is not shown.
fn approval_arguments(arguments: &serde_json::Value) -> Option<String> {
    /// Escaping the text for the frame at most doubles it, so it stays below
    /// `child_protocol::MAX_FRAME_BYTES`.
    const MAX_LEN: usize = 256 * 1024;
    let text = arguments.to_string();
    (text.len() <= MAX_LEN).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::Session;
    use std::path::{Path, PathBuf};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        project: PathBuf,
    }

    fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join("Cargo.toml"), "[workspace]\n")?;
        write_fixture_uia(&home)?;
        Ok(Fixture {
            _dir: dir,
            home,
            project,
        })
    }

    fn write_fixture_uia(home: &Path) -> std::io::Result<()> {
        let profile_dir = home.join("profiles").join("default");
        let agent_dir = profile_dir.join("agents").join("fixture-uia");
        std::fs::create_dir_all(&agent_dir)?;
        std::fs::write(
            agent_dir.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
        )?;
        std::fs::write(
            profile_dir.join("config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
        )
    }

    /// Builds a real (offline) session so `translate_event`/
    /// `translate_turn_report` are exercised against genuine
    /// `harwness_sdk` types — those are `#[non_exhaustive]` and cannot be
    /// hand-built outside their own crate, so an "injected session" here
    /// means an offline-echo backend standing in for a model, not a mock.
    fn offline_session(fixture: &Fixture) -> Result<Session, Box<dyn std::error::Error>> {
        let session = Harwness::builder()
            .home(&fixture.home)
            .cwd(&fixture.project)
            .scaffold_home(false)
            .ephemeral(true)
            .offline_echo("pong")
            .build()?
            .session()?;
        Ok(session)
    }

    #[tokio::test]
    async fn worker_reader_latches_queued_cancel_before_first_send() -> TestResult {
        use harw_types::cancel::CancelToken;
        let (read, mut owner) = tokio::io::duplex(256);
        owner
            .write_all(encode_line(&ParentToChild::Cancel)?.as_bytes())
            .await?;
        let token = CancelToken::new();
        let (outbound, _) = mpsc::unbounded_channel();
        let approvals = Arc::new(RelayApprovals::new(outbound.clone()));
        let mut frames = FrameReader::new(BufReader::new(read));
        let (ready, opened) = oneshot::channel();
        let (_finish, done) = oneshot::channel();
        let cancellation = ChildCancellation::Mounted(token.clone());
        supervise_controls(
            &mut frames,
            approvals,
            cancellation,
            outbound,
            ready,
            done,
            ModelReplies::default(),
        )
        .await;
        opened.await?;
        assert!(
            token.is_cancelled(),
            "cancel must latch before building the session"
        );
        assert!(
            token.child().is_cancelled(),
            "the first turn inherits a retired attempt"
        );
        Ok(())
    }

    #[tokio::test]
    async fn worker_reader_retires_while_construction_is_blocked() -> TestResult {
        use harw_types::cancel::CancelToken;
        let (read, owner) = tokio::io::duplex(256);
        let token = CancelToken::new();
        let (outbound, _) = mpsc::unbounded_channel();
        let approvals = Arc::new(RelayApprovals::new(outbound.clone()));
        let (ready, opened) = oneshot::channel();
        let (_finish, done) = oneshot::channel();
        let cancellation = ChildCancellation::Mounted(token.clone());
        let reader = tokio::spawn(async move {
            let mut frames = FrameReader::new(BufReader::new(read));
            supervise_controls(
                &mut frames,
                approvals,
                cancellation,
                outbound,
                ready,
                done,
                ModelReplies::default(),
            )
            .await
        });
        opened.await?;
        let (building, started) = oneshot::channel();
        let (release, stalled) = std::sync::mpsc::channel();
        let construction = tokio::task::spawn_blocking(move || {
            let _ = building.send(());
            stalled.recv_timeout(std::time::Duration::from_secs(2))
        });
        started.await?;
        drop(owner);
        tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled()).await?;
        release.send(())?;
        construction.await??;
        assert!(!reader.await?);
        Ok(())
    }

    #[tokio::test]
    async fn translate_turn_report_maps_a_completed_turn() -> TestResult {
        let fixture = fixture()?;
        let mut session = offline_session(&fixture)?;
        let report = session.send("ping").await?;

        let frame = translate_turn_report(&report);
        match frame {
            ChildToParent::Result {
                status,
                text,
                continuation,
                ..
            } => {
                assert_eq!(status, ChildResultStatus::Completed);
                assert_eq!(text.as_deref(), Some("pong"));
                assert_eq!(continuation, None, "only a budget end is resumable");
            }
            other => return Err(format!("unexpected frame: {other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn translate_event_covers_a_real_finished_event() -> TestResult {
        let fixture = fixture()?;
        let mut session = offline_session(&fixture)?;
        let mut events = session.events();
        let _report = session.send("ping").await?;

        let mut saw_finished = false;
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), events.next()).await
        {
            let json = translate_event(&event);
            assert!(json.get("kind").is_some(), "every event carries a kind");
            if json["kind"] == "finished" {
                assert_eq!(json["status"], "completed");
                saw_finished = true;
            }
        }
        assert!(saw_finished, "expected a translated Finished event");
        Ok(())
    }

    #[test]
    fn narrow_rights_intersects_tools_and_ands_booleans() {
        let manifest = ChildRights {
            tools: BTreeSet::from(["fs.read".to_owned(), "fs.write".to_owned()]),
            write: true,
            shell: true,
            ..Default::default()
        };
        let from_parent = ChildRights {
            tools: BTreeSet::from(["fs.read".to_owned()]),
            write: true,
            shell: false,
            ..Default::default()
        };
        let narrowed = narrow_rights(&manifest, &from_parent);
        assert_eq!(narrowed.tools, BTreeSet::from(["fs.read".to_owned()]));
        assert!(narrowed.write);
        assert!(!narrowed.shell);
    }

    #[test]
    fn narrow_rights_never_widens_full_access() {
        let manifest = ChildRights {
            full_access: true,
            ..Default::default()
        };
        let from_parent = ChildRights {
            full_access: false,
            ..Default::default()
        };
        assert!(!narrow_rights(&manifest, &from_parent).full_access);
        assert!(!narrow_rights(&from_parent, &manifest).full_access);
    }

    /// A ceiling as [`own_ceiling`] yields it: manifest rights, automatic
    /// approval allowed, a manifest token budget.
    fn ceiling() -> EffectiveRights {
        EffectiveRights {
            tools: BTreeSet::from(["fs.read".to_owned(), "fs.write".to_owned()]),
            network_hosts: BTreeSet::from(["example.com".to_owned()]),
            network_open: true,
            write: true,
            shell: false,
            host: false,
            full_access: true,
            budget: Some(Budget {
                max_tokens: Some(10_000),
                ..Budget::default()
            }),
        }
    }

    #[test]
    fn effective_child_rights_intersects_ceiling_and_parent() {
        let from_parent = ChildRights {
            tools: BTreeSet::from(["fs.read".to_owned(), "shell.exec".to_owned()]),
            network_hosts: BTreeSet::from(["example.com".to_owned(), "evil.test".to_owned()]),
            network_open: true,
            write: false,
            shell: true,
            host: true,
            full_access: false,
        };
        let rights = effective_child_rights(ceiling(), &from_parent, None);
        // A tool/host/right only one side allows never survives.
        assert_eq!(rights.tools, BTreeSet::from(["fs.read".to_owned()]));
        assert_eq!(
            rights.network_hosts,
            BTreeSet::from(["example.com".to_owned()])
        );
        assert!(rights.network_open);
        assert!(!rights.write, "the parent withheld write");
        assert!(!rights.shell, "the manifest never admitted a shell");
        assert!(!rights.host);
        assert!(!rights.full_access, "no auto-approval without the parent");
        assert_eq!(
            rights.budget.as_ref().and_then(|budget| budget.max_tokens),
            Some(10_000),
            "the manifest budget survives when the parent sets none"
        );
    }

    #[test]
    fn effective_child_rights_passes_on_the_parents_full_access_grant() {
        let from_parent = ChildRights {
            tools: BTreeSet::from(["fs.read".to_owned()]),
            full_access: true,
            ..Default::default()
        };
        let rights = effective_child_rights(ceiling(), &from_parent, None);
        assert!(rights.full_access);
        // …but it never widens a set the parent did not grant.
        assert_eq!(rights.tools, BTreeSet::from(["fs.read".to_owned()]));
        assert!(!rights.write);
    }

    #[test]
    fn effective_child_rights_never_exceeds_a_narrowed_ceiling() {
        let mut narrowed = ceiling();
        narrowed.full_access = false;
        narrowed.tools = BTreeSet::from(["fs.read".to_owned()]);
        let from_parent = ChildRights {
            tools: BTreeSet::from(["fs.read".to_owned(), "fs.write".to_owned()]),
            write: true,
            full_access: true,
            ..Default::default()
        };
        let rights = effective_child_rights(narrowed, &from_parent, None);
        assert!(!rights.full_access);
        assert_eq!(rights.tools, BTreeSet::from(["fs.read".to_owned()]));
    }

    #[test]
    fn effective_child_rights_takes_the_stricter_budget() {
        let parent_budget = Budget {
            max_tokens: Some(500),
            max_tool_calls: Some(3),
            ..Budget::default()
        };
        let rights =
            effective_child_rights(ceiling(), &ChildRights::default(), Some(&parent_budget));
        let budget = rights.budget.unwrap_or_default();
        assert_eq!(budget.max_tokens, Some(500));
        assert_eq!(budget.max_tool_calls, Some(3));
    }

    #[test]
    fn own_ceiling_allows_full_access_but_keeps_the_other_flags() {
        use harw_agent_dsl::ir_v2::{
            FilesystemPermissions, NetworkMode, NetworkPermissions, SpawnPermissions,
        };
        let permissions = Permissions {
            tools: vec!["fs.read".to_owned(), "fs.write".to_owned()],
            forbidden_tools: Vec::new(),
            capabilities: Vec::new(),
            filesystem: FilesystemPermissions {
                read: true,
                write: true,
                ..FilesystemPermissions::default()
            },
            network: NetworkPermissions {
                mode: NetworkMode::Off,
                tools: Vec::new(),
                hosts: Vec::new(),
            },
            shell: false,
            host: false,
            spawn: SpawnPermissions::default(),
            budget: None,
            required_env: Vec::new(),
        };
        let flags = RightsFlags {
            deny_tools: vec!["fs.write".to_owned()],
            read_only: true,
            full_access: false,
            ..RightsFlags::default()
        };
        let rights = own_ceiling(&permissions, &flags);
        assert!(
            rights.full_access,
            "the ceiling leaves the grant to the parent"
        );
        assert!(!rights.tools.contains("fs.write"));
        assert!(!rights.write);
    }

    #[test]
    fn approval_arguments_are_complete_or_refused() {
        let command = format!("echo {}; rm -r build", "ä".repeat(300));
        let long = serde_json::json!({ "command": command });
        assert_eq!(approval_arguments(&long), Some(long.to_string()));

        let too_large = serde_json::json!({ "data": "x".repeat(256 * 1024) });
        assert_eq!(approval_arguments(&too_large), None);
    }
}
