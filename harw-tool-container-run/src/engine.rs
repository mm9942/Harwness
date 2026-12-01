//! Running one [`ContainerPlan`]: `create`, read back, verify, only then
//! `start`; bounded output.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use harw_command::{CommandEnd, CommandOutput, CommandPort, CommandRequest, CommandSandbox};
use harw_job::Persistence;
use harw_tool_container::{
    ContainerId, ContainerPlan, Readback, Stage, StartRefusal, VerifiedContainer,
};
use harw_types::cancel::{CancelReason, CancelToken};

use crate::inspect::{parse_inspect, recovered_container_id};
use crate::lifecycle::ContainerReceipt;

#[cfg(all(target_os = "linux", feature = "eop-worker"))]
mod worker;
#[cfg(all(target_os = "linux", feature = "eop-worker"))]
pub use worker::{BootedWorker, ContainerWorkerBinding};

struct CreatedContainer {
    id: ContainerId,
    receipt: ContainerReceipt,
}

/// Maximum captured output budget for one engine command; excess output is
/// dropped and reported as truncated by the job runtime.
pub const MAX_STREAM_BYTES: usize = 64 * 1024;
/// Time one engine helper command (`create`, `inspect`, `rm`) may take.
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);
/// Extra wall time beyond the plan's timeout before the container is killed.
const GRACE: Duration = Duration::from_secs(5);

/// Captured process result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutput {
    /// Exit code (`None` when killed by a signal).
    pub exit_code: Option<i32>,
    /// Captured stdout (lossy UTF-8, bounded).
    pub stdout: String,
    /// Captured stderr (lossy UTF-8, bounded).
    pub stderr: String,
    /// Output beyond the bound was dropped.
    pub truncated: bool,
    /// The wall-time limit hit and the container was killed.
    pub timed_out: bool,
    /// The run was cancelled and the container killed.
    pub cancelled: bool,
}

/// What a run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineRun {
    /// Process result.
    pub output: RunOutput,
    /// The read-back the container passed **before** it was started (always
    /// present for a started container).
    pub readback: Option<Readback>,
}

/// Why a run did not complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The engine process could not be started.
    Spawn(String),
    /// The read-back did not prove every restriction; the container was
    /// removed without ever running. The list names the dimensions that were
    /// not enforced or could not be verified.
    NotEnforced(Vec<String>),
    /// The engine could not create or read back the container, or a bind
    /// source changed; nothing ran.
    Unverified(String),
    /// Custody was retained because the container's absence could not be proved.
    CleanupPending {
        /// The generated run name.
        container: String,
        /// Why the owner could not confirm absence.
        reason: String,
    },
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(reason) => write!(f, "could not start the container engine: {reason}"),
            Self::NotEnforced(dimensions) => write!(
                f,
                "the engine did not prove the requested isolation ({}); the container was removed without running",
                dimensions.join(", ")
            ),
            Self::CleanupPending { container, reason } => {
                write!(f, "cleanup pending for {container}: {reason}")
            }
            Self::Unverified(reason) => {
                write!(
                    f,
                    "the container could not be verified, nothing ran: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for EngineError {}

/// Boxed future of an engine call.
pub type EngineFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs plans. A seam so tools are testable without an engine.
pub trait ContainerEngine: Send + Sync {
    /// Runs `plan` to completion, timeout or cancellation.
    fn run<'a>(
        &'a self,
        plan: &'a ContainerPlan,
        cancel: Option<&'a CancelToken>,
    ) -> EngineFuture<'a, Result<EngineRun, EngineError>>;
}

/// Podman via its CLI, with a cleared environment
/// ([`harw_tool_container::engine_environment`]).
#[derive(Debug, Clone)]
pub struct PodmanEngine {
    env: Vec<(String, String)>,
    grace: Duration,
    lifecycle_dir: Option<PathBuf>,
    port: Option<std::sync::Arc<dyn CommandPort>>,
}

impl PodmanEngine {
    /// Engine whose process environment is exactly `env`.
    #[must_use]
    pub fn new(env: Vec<(String, String)>) -> Self {
        Self {
            env,
            grace: GRACE,
            lifecycle_dir: None,
            port: None,
        }
    }

    /// Operator-owned directory for unresolved lifecycle receipts.
    #[must_use]
    pub fn with_lifecycle_dir(mut self, directory: PathBuf) -> Self {
        self.lifecycle_dir = Some(directory);
        self
    }

    /// Explicit command-runtime injection for embedders and tests.
    #[must_use]
    pub fn with_command_port(mut self, port: std::sync::Arc<dyn CommandPort>) -> Self {
        self.port = Some(port);
        self
    }

    fn port(&self) -> Result<std::sync::Arc<dyn CommandPort>, EngineError> {
        self.port
            .clone()
            .or_else(harw_command::installed)
            .ok_or_else(|| {
                EngineError::Spawn(
                    "no job-backed command runtime is installed for the container engine"
                        .to_owned(),
                )
            })
    }

    /// Extra wall time beyond the plan's timeout before the container is
    /// removed (tests shorten it).
    #[must_use]
    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Convert one verified lifecycle stage into a job-backed command request.
    fn request(
        &self,
        plan: &ContainerPlan,
        stage: Stage<'_>,
        timeout: Duration,
    ) -> Result<CommandRequest, EngineError> {
        let lookup = |name: &str| {
            self.env
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let command = plan
            .to_command(stage, &lookup)
            .map_err(|error| EngineError::Unverified(error.to_string()))?;

        let mut request = CommandRequest::new(
            command.get_program().to_string_lossy().into_owned(),
            std::path::PathBuf::from("/"),
            timeout,
        );
        request.args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        request.env = command
            .get_envs()
            .filter_map(|(name, value)| {
                value.map(|value| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect();
        request.max_output_bytes = MAX_STREAM_BYTES;
        request.sandbox = CommandSandbox::Host;
        request.persistence = Persistence::MetadataOnly;
        request.output = CommandOutput::Capture;
        Ok(request)
    }

    /// Runs one engine helper stage through the shared job runtime.
    async fn short(
        &self,
        plan: &ContainerPlan,
        stage: Stage<'_>,
    ) -> Result<harw_command::CommandOutcome, EngineError> {
        let request = self.request(plan, stage, HELPER_TIMEOUT)?;
        let outcome = self.port()?.run(request, CancelToken::default()).await;
        match &outcome.end {
            CommandEnd::Failed(reason) => Err(EngineError::Spawn(reason.clone())),
            CommandEnd::TimedOut => Err(EngineError::Unverified(
                "the engine did not answer in time".to_owned(),
            )),
            CommandEnd::Cancelled => Err(EngineError::Unverified(
                "the engine helper was cancelled".to_owned(),
            )),
            _ => Ok(outcome),
        }
    }

    async fn create_owned(
        &self,
        plan: &ContainerPlan,
        cancel: &CancelToken,
    ) -> Result<Option<CreatedContainer>, EngineError> {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let rootless = self.short(plan, Stage::Rootless).await?;
        if !rootless.is_success() || rootless.truncated || rootless.stdout.trim_ascii() != b"true" {
            return Err(EngineError::Unverified(
                "the selected Podman engine did not prove rootless operation".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let directory = self.lifecycle_dir.as_deref().ok_or_else(|| {
            EngineError::Unverified("the container owner has no receipt directory".to_owned())
        })?;
        let receipt = ContainerReceipt::reserve(directory, plan)
            .map_err(|error| EngineError::Unverified(format!("record create intent: {error}")))?;
        if cancel.is_cancelled() {
            receipt.complete().map_err(|error| pending(plan, error))?;
            return Ok(None);
        }

        // Let the bounded create command settle even if the caller goes away.
        // Cancellation cannot erase its custody or lose the returned ID.
        let created = self.short(plan, Stage::Create).await;
        let id = match &created {
            Ok(output) if output.is_success() && !output.truncated => {
                ContainerId::parse(&String::from_utf8_lossy(&output.stdout).trim()).ok()
            }
            _ => None,
        };
        let Some(id) = id else {
            let reason = match created {
                Ok(output) if !output.is_success() => {
                    format!("create failed: {}", first_line(&output.stderr))
                }
                Ok(_) => "create did not return a verified container ID".to_owned(),
                Err(error) => error.to_string(),
            };
            let recovered = match self.short(plan, Stage::InspectRun).await {
                Ok(output) if output.is_success() && !output.truncated => {
                    recovered_container_id(&output.stdout, plan)
                }
                _ => None,
            };
            if let Some(id) = recovered {
                self.finish_removal(plan, &id, &receipt).await?;
                return Err(EngineError::Unverified(reason));
            }
            if let Err(error) = receipt.update(plan, None, "create-uncertain") {
                tracing::error!(container = plan.container_name(), %error, "container custody update failed");
            }
            return Err(pending(plan, reason));
        };

        // Preserve the ID before any start. An inability to update the
        // receipt still leaves the create intent and triggers removal.
        if let Err(error) = receipt.known(plan, &id) {
            self.finish_removal(plan, &id, &receipt).await?;
            return Err(EngineError::Unverified(format!(
                "record container ID: {error}"
            )));
        }
        Ok(Some(CreatedContainer { id, receipt }))
    }

    async fn run_owned(
        &self,
        plan: &ContainerPlan,
        cancel: CancelToken,
    ) -> Result<EngineRun, EngineError> {
        let Some(CreatedContainer { id, receipt }) = self.create_owned(plan, &cancel).await? else {
            return Ok(cancelled_before_start());
        };
        let result = self.run_created(plan, &id, cancel).await;
        self.finish_removal(plan, &id, &receipt).await?;
        result
    }

    async fn verify_created(
        &self,
        plan: &ContainerPlan,
        id: &ContainerId,
    ) -> Result<(VerifiedContainer, Readback), EngineError> {
        let inspected = self.short(plan, Stage::Inspect(id)).await?;
        if !inspected.is_success() || inspected.truncated {
            return Err(EngineError::Unverified(
                "the container could not be read back".to_owned(),
            ));
        }
        #[cfg(all(target_os = "linux", feature = "eop-worker"))]
        if plan.has_worker_broker() && !worker::verified_worker_image(&inspected.stdout, plan) {
            return Err(EngineError::Unverified(
                "worker image read-back differs from deployment".to_owned(),
            ));
        }
        let facts =
            parse_inspect(&String::from_utf8_lossy(&inspected.stdout)).map_err(|reason| {
                EngineError::Unverified(format!("unreadable inspect output: {reason}"))
            })?;
        let readback = plan.verify(id, &facts);
        let verified = plan
            .authorize_start(id, &facts)
            .map_err(|refusal| match refusal {
                StartRefusal::Sources(error) => EngineError::Unverified(error.to_string()),
                StartRefusal::NotEnforced(readback) => EngineError::NotEnforced(
                    readback
                        .failures()
                        .iter()
                        .map(|dimension| format!("{dimension:?}"))
                        .collect(),
                ),
            })?;
        Ok((verified, readback))
    }

    async fn run_created(
        &self,
        plan: &ContainerPlan,
        id: &ContainerId,
        cancel: CancelToken,
    ) -> Result<EngineRun, EngineError> {
        if cancel.is_cancelled() {
            return Ok(cancelled_before_start());
        }
        let (verified, readback) = self.verify_created(plan, id).await?;
        if cancel.is_cancelled() {
            return Ok(cancelled_before_start());
        }
        let limit = Duration::from_secs(u64::from(plan.timeout_s())) + self.grace;
        let request = self.request(plan, Stage::Start(&verified), limit)?;
        let outcome = self.port()?.run(request, cancel).await;
        let exit_code = match outcome.end {
            CommandEnd::Exited => Some(outcome.exit_code),
            CommandEnd::Signaled(_)
            | CommandEnd::TimedOut
            | CommandEnd::OutputLimit
            | CommandEnd::Cancelled => None,
            CommandEnd::Failed(reason) => return Err(EngineError::Spawn(reason)),
        };
        Ok(EngineRun {
            output: RunOutput {
                exit_code,
                stdout: String::from_utf8_lossy(&outcome.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&outcome.stderr).into_owned(),
                truncated: outcome.truncated || outcome.end == CommandEnd::OutputLimit,
                timed_out: outcome.end == CommandEnd::TimedOut,
                cancelled: outcome.end == CommandEnd::Cancelled,
            },
            readback: Some(readback),
        })
    }

    async fn finish_removal(
        &self,
        plan: &ContainerPlan,
        id: &ContainerId,
        receipt: &ContainerReceipt,
    ) -> Result<(), EngineError> {
        let removal = self.short(plan, Stage::Remove(id)).await;
        match removal {
            Ok(output) if output.is_success() => {
                receipt.complete().map_err(|error| pending(plan, error))
            }
            failed => {
                let reason = match failed {
                    Ok(output) => format!("remove failed: {}", first_line(&output.stderr)),
                    Err(error) => error.to_string(),
                };
                if let Err(error) = receipt.update(plan, Some(id), "remove-unconfirmed") {
                    tracing::error!(container = plan.container_name(), %error, "container custody update failed");
                }
                Err(pending(plan, reason))
            }
        }
    }
}

fn pending(plan: &ContainerPlan, detail: impl std::fmt::Display) -> EngineError {
    let container = plan.container_name().to_owned();
    let reason = detail.to_string();
    tracing::error!(%container, "container cleanup unresolved");
    EngineError::CleanupPending { container, reason }
}

fn cancelled_before_start() -> EngineRun {
    EngineRun {
        output: RunOutput {
            cancelled: true,
            ..RunOutput::default()
        },
        readback: None,
    }
}

/// First line of the engine's stderr, bounded for error reporting.
fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

struct CancelOwnerOnDrop(CancelToken);

impl Drop for CancelOwnerOnDrop {
    fn drop(&mut self) {
        self.0.cancel(CancelReason::Parent);
    }
}

impl ContainerEngine for PodmanEngine {
    fn run<'a>(
        &'a self,
        plan: &'a ContainerPlan,
        cancel: Option<&'a CancelToken>,
    ) -> EngineFuture<'a, Result<EngineRun, EngineError>> {
        Box::pin(async move {
            if plan.has_worker_broker() {
                return Err(EngineError::Unverified(
                    "a worker broker plan requires its admitted owner".to_owned(),
                ));
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Ok(cancelled_before_start());
            }
            // Keep custody in a separate task, while actual process execution,
            // deadlines and cancellation still belong to CommandPort jobs.
            let owner = self.clone().with_command_port(self.port()?);
            let plan = plan.clone();
            let cancel = cancel.map_or_else(CancelToken::new, CancelToken::child);
            let _waiting = CancelOwnerOnDrop(cancel.clone());
            tokio::spawn(async move { owner.run_owned(&plan, cancel).await })
                .await
                .map_err(|error| EngineError::Spawn(format!("container owner stopped: {error}")))?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_tool_container::{HostPath, ImageRef, Profile, RunConfig, RunRequest};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CID: &str = "ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12ab12";

    /// The inspect document a correct engine would return for `plan`.
    fn inspect_json(plan: &ContainerPlan, tweak: impl FnOnce(&mut serde_json::Value)) -> String {
        let expected = plan.expected();
        let (owner, run_id) = plan.run_owner();
        let mounts: Vec<serde_json::Value> = expected
            .mounts
            .iter()
            .map(|m| {
                serde_json::json!({
                    "Type": "bind", "Source": m.source,
                    "Destination": m.destination, "RW": !m.read_only
                })
            })
            .collect();
        let mut doc = serde_json::json!([{
            "Id": CID,
            "Name": plan.container_name(),
            "EffectiveCaps": null,
            "HostConfig": {
                "Privileged": false, "CapAdd": null,
                "NetworkMode": "none", "ReadonlyRootfs": true,
                "SecurityOpt": ["no-new-privileges"],
                "Memory": expected.memory_bytes, "MemorySwap": expected.memory_bytes,
                "PidsLimit": expected.pids_limit
            },
            "Config": {"Timeout": expected.timeout_s, "Labels": {
                "harw.owner": owner,
                "harw.run": run_id,
                "harw.profile": "hermetic"
            }},
            "Mounts": mounts
        }]);
        tweak(&mut doc[0]);
        doc.to_string()
    }

    /// A fake `podman`: `create` prints the id, `inspect` cats `inspect.json`
    /// (fails when absent), `start` runs `run_body`, `rm` appends to
    /// `rm.log`. Every verb is logged to `calls.log`.
    fn fake_podman(dir: &Path, run_body: &str) -> TestResult<String> {
        let path = dir.join("podman");
        let script = format!(
            "#!/bin/sh
d=\"$(dirname \"$0\")\"\necho \"$1\" >> \"$d/calls.log\"\ncase \"$1\" in\n  info) if [ -f \"$d/rootless\" ]; then cat \"$d/rootless\"; else echo true; fi ;;\n  create) if [ -f \"$d/lose-create-id\" ]; then echo unknown; else echo {CID}; fi ;;\n  inspect) if [ -f \"$d/pause-inspect\" ]; then sleep 1; fi; cat \"$d/inspect.json\" ;;\n  start) {run_body} ;;\n  rm) [ ! -f \"$d/fail-remove\" ] || exit 1; echo removed >> \"$d/rm.log\" ;;\nesac\n"
        );
        std::fs::write(&path, script)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path.to_string_lossy().into_owned())
    }

    fn calls(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn plan(executable: &str, workspace: &Path, timeout: Option<u32>) -> TestResult<ContainerPlan> {
        let ws = HostPath::canonicalize(&workspace.to_string_lossy())?;
        let config = RunConfig::new(executable, &ws, "t1", "ses1")?;
        let image = ImageRef::parse(&format!("docker.io/library/rust@sha256:{HEX}"))?;
        let mut request = RunRequest::new(image, Profile::Hermetic, vec!["true".to_owned()])?;
        if let Some(seconds) = timeout {
            request = request.with_timeout_s(seconds);
        }
        Ok(ContainerPlan::build(&config, &request)?)
    }

    fn engine(state_dir: &Path) -> TestResult<PodmanEngine> {
        let port = harw_command::JobCommandPort::host(&state_dir.join("jobs"))
            .map_err(std::io::Error::other)?;
        let port: std::sync::Arc<dyn harw_command::CommandPort> = std::sync::Arc::new(port);
        Ok(
            PodmanEngine::new(vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())])
                .with_command_port(port)
                .with_lifecycle_dir(state_dir.join("receipts"))
                .with_grace(Duration::ZERO),
        )
    }

    /// A workspace directory with the fake engine next to it (the engine
    /// directory is not the mounted one).
    fn setup(run_body: &str) -> TestResult<(tempfile::TempDir, tempfile::TempDir, String)> {
        let bin = tempfile::tempdir()?;
        let ws = tempfile::tempdir()?;
        let exe = fake_podman(bin.path(), run_body)?;
        Ok((bin, ws, exe))
    }

    #[tokio::test]
    async fn rootful_engine_is_refused_before_any_container_is_created() -> TestResult {
        let (bin, ws, exe) = setup("exit 99")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("rootless"), "false\n")?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        let result = engine(bin.path())?.run(&plan, None).await;
        assert!(matches!(result, Err(EngineError::Unverified(reason))
            if reason.contains("rootless")));
        assert_eq!(calls(bin.path()), ["info"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_cancelled_job_does_not_contact_the_engine() -> TestResult {
        let (bin, ws, exe) = setup("exit 99")?;
        let plan = plan(&exe, ws.path(), None)?;
        let token = CancelToken::new();
        token.cancel(harw_types::cancel::CancelReason::User);
        let run = engine(bin.path())?.run(&plan, Some(&token)).await?;
        assert!(run.output.cancelled);
        assert!(calls(bin.path()).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_verified_container_is_created_inspected_started_and_removed_in_order() -> TestResult
    {
        let (bin, ws, exe) = setup("echo out-line; echo err-line >&2; sleep 1")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        let run = engine(bin.path())?.run(&plan, None).await?;
        assert_eq!(run.output.exit_code, Some(0));
        assert_eq!(run.output.stdout.trim(), "out-line");
        assert_eq!(run.output.stderr.trim(), "err-line");
        assert!(run.readback.as_ref().is_some_and(Readback::all_enforced));
        assert_eq!(
            calls(bin.path()),
            ["info", "create", "inspect", "start", "rm"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_unenforced_dimension_is_removed_and_never_started() -> TestResult {
        let (bin, ws, exe) = setup("echo SHOULD-NOT-RUN")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(
            bin.path().join("inspect.json"),
            inspect_json(&plan, |doc| {
                doc["HostConfig"]["NetworkMode"] = "host".into()
            }),
        )?;
        let result = engine(bin.path())?.run(&plan, None).await;
        assert!(
            matches!(&result, Err(EngineError::NotEnforced(d)) if d == &["Network".to_owned()]),
            "{result:?}"
        );
        assert_eq!(
            calls(bin.path()),
            ["info", "create", "inspect", "rm"],
            "no start"
        );
        Ok(())
    }

    #[tokio::test]
    async fn capabilities_count_only_when_the_effective_set_is_empty() -> TestResult {
        let (bin, ws, exe) = setup("echo SHOULD-NOT-RUN")?;
        let plan = plan(&exe, ws.path(), None)?;
        // The engine claims CapDrop ALL but the process still holds a capability.
        std::fs::write(
            bin.path().join("inspect.json"),
            inspect_json(&plan, |doc| {
                doc["HostConfig"]["CapDrop"] = serde_json::json!(["ALL"]);
                doc["EffectiveCaps"] = serde_json::json!(["CAP_NET_RAW"]);
            }),
        )?;
        let result = engine(bin.path())?.run(&plan, None).await;
        assert!(
            matches!(&result, Err(EngineError::NotEnforced(d)) if d == &["Capabilities".to_owned()]),
            "{result:?}"
        );
        assert!(!calls(bin.path()).contains(&"start".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn an_engine_that_cannot_be_read_back_means_nothing_runs() -> TestResult {
        let (bin, ws, exe) = setup("echo SHOULD-NOT-RUN")?;
        let plan = plan(&exe, ws.path(), None)?;
        // No inspect.json: every inspect fails.
        let result = engine(bin.path())?.run(&plan, None).await;
        assert!(
            matches!(result, Err(EngineError::Unverified(_))),
            "{result:?}"
        );
        assert_eq!(calls(bin.path()), ["info", "create", "inspect", "rm"]);
        Ok(())
    }

    #[tokio::test]
    async fn another_container_id_in_the_read_back_is_refused() -> TestResult {
        let (bin, ws, exe) = setup("echo SHOULD-NOT-RUN")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(
            bin.path().join("inspect.json"),
            inspect_json(&plan, |doc| doc["Id"] = "cd".repeat(32).into()),
        )?;
        let result = engine(bin.path())?.run(&plan, None).await;
        assert!(
            matches!(&result, Err(EngineError::NotEnforced(d)) if d == &["Identity".to_owned()]),
            "{result:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn output_beyond_the_bound_is_dropped_and_flagged() -> TestResult {
        let (bin, ws, exe) = setup("head -c 200000 /dev/zero | tr '\\0' x")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        let run = engine(bin.path())?.run(&plan, None).await?;
        assert_eq!(run.output.stdout.len(), MAX_STREAM_BYTES);
        assert!(run.output.truncated);
        Ok(())
    }

    #[tokio::test]
    async fn the_wall_time_limit_removes_a_hanging_container() -> TestResult {
        let (bin, ws, exe) = setup("sleep 30")?;
        let plan = plan(&exe, ws.path(), Some(1))?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        let started = std::time::Instant::now();
        let run = engine(bin.path())?.run(&plan, None).await?;
        assert!(run.output.timed_out);
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(bin.path().join("rm.log").exists(), "rm --force was issued");
        Ok(())
    }

    async fn wait_until(test: impl Fn() -> bool) -> TestResult {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !test() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    async fn cancel_through_outer_race(phase: &str) -> TestResult {
        let (bin, ws, exe) = setup("sleep 30")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        if phase == "inspect" {
            std::fs::write(bin.path().join("pause-inspect"), "")?;
        }
        let owner = engine(bin.path())?;
        let cancel = CancelToken::new();
        let canceller = async {
            wait_until(|| calls(bin.path()).iter().any(|call| call == phase)).await?;
            cancel.cancel(harw_types::cancel::CancelReason::User);
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        let outer = async {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Ok(()),
                result = owner.run(&plan, Some(&cancel)) => {
                    Err(std::io::Error::other(format!("tool returned before cancellation: {result:?}")))
                }
            }
        };
        let (cancelled, result) = tokio::join!(canceller, outer);
        cancelled?;
        result?;
        wait_until(|| bin.path().join("rm.log").exists()).await?;
        if phase == "inspect" {
            assert!(!calls(bin.path()).contains(&String::from("start")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn outer_cancel_after_create_keeps_the_owner_cleanup_alive() -> TestResult {
        cancel_through_outer_race("inspect").await
    }

    #[tokio::test]
    async fn outer_cancel_after_start_keeps_the_owner_cleanup_alive() -> TestResult {
        cancel_through_outer_race("start").await
    }

    #[tokio::test]
    async fn removal_failure_is_reported_and_leaves_an_owner_receipt() -> TestResult {
        let (bin, ws, exe) = setup("exit 0")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        std::fs::write(bin.path().join("fail-remove"), "")?;
        let outcome = engine(bin.path())?.run(&plan, None).await;
        assert!(outcome.is_err(), "cleanup failure must reach the caller");
        let receipt = std::fs::read_dir(bin.path().join("receipts"))?
            .next()
            .ok_or("missing unresolved container receipt")??;
        assert!(std::fs::read_to_string(receipt.path())?.contains(CID));
        Ok(())
    }

    #[tokio::test]
    async fn uncertain_create_reconciles_exact_labels_or_retains_custody() -> TestResult {
        for matching_owner in [true, false] {
            let (bin, ws, exe) = setup("exit 99")?;
            let plan = plan(&exe, ws.path(), None)?;
            std::fs::write(bin.path().join("lose-create-id"), "")?;
            std::fs::write(
                bin.path().join("inspect.json"),
                inspect_json(&plan, |document| {
                    if !matching_owner {
                        document["Config"]["Labels"]["harw.owner"] = "foreign".into();
                    }
                }),
            )?;
            let outcome = engine(bin.path())?.run(&plan, None).await;
            let mut receipts = std::fs::read_dir(bin.path().join("receipts"))?;
            assert!(!calls(bin.path()).contains(&String::from("start")));
            if matching_owner {
                assert!(matches!(outcome, Err(EngineError::Unverified(_))));
                assert!(bin.path().join("rm.log").exists());
                assert!(receipts.next().is_none());
            } else {
                assert!(matches!(outcome, Err(EngineError::CleanupPending { .. })));
                assert!(!bin.path().join("rm.log").exists());
                let receipt = receipts.next().ok_or("missing uncertain receipt")??;
                let content = std::fs::read_to_string(receipt.path())?;
                assert!(content.contains("create-uncertain"));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_removes_the_container() -> TestResult {
        let (bin, ws, exe) = setup("sleep 30")?;
        let plan = plan(&exe, ws.path(), None)?;
        std::fs::write(bin.path().join("inspect.json"), inspect_json(&plan, |_| {}))?;
        let token = CancelToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            canceller.cancel(harw_types::cancel::CancelReason::User);
        });
        let run = engine(bin.path())?.run(&plan, Some(&token)).await?;
        assert!(run.output.cancelled);
        assert!(bin.path().join("rm.log").exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_engine_is_a_spawn_error() -> TestResult {
        let ws = tempfile::tempdir()?;
        let plan = plan("/nonexistent/podman", ws.path(), None)?;
        let result = engine(ws.path())?.run(&plan, None).await;
        assert!(matches!(result, Err(EngineError::Spawn(_))), "{result:?}");
        Ok(())
    }
}
