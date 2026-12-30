//! [`RunnerContext`]: everything one runner invocation carries once the
//! embedded artifact is verified and its rights are narrowed.
//!
//! # Description
//! Built once in [`crate::run_embedded`]/[`crate::run_from_current_exe`],
//! then handed by value to whichever interface (`iface::cli::run`,
//! `iface::mcp::run`, …) or `crate::child::run_child` was chosen. An
//! interface builds its [`harwness_sdk::Harwness`] from
//! [`RunnerContext::harwness`] rather than constructing one itself, so every
//! interface embeds the same agent the same way.

use std::io;
use std::sync::{Arc, Once};

use harw_agent_artifact::Bundle;
use harw_agent_dsl::ir_v2::{AgentIr, ChildExecution, Interface};
use harw_runtime::EmbeddedAgent;
use harwness_sdk::{EmbeddedIngress, Harwness, HarwnessBuilder};

use crate::args::RunnerArgs;
use crate::error::RunnerError;
use crate::job_child_backend::JobChildBackend;

/// The environment variable that carries the offline echo's reply text.
pub const OFFLINE_ECHO_ENV: &str = "HARW_OFFLINE_ECHO";

/// The reply the offline echo gives with `--offline-echo` but no
/// [`OFFLINE_ECHO_ENV`] text.
const DEFAULT_OFFLINE_ECHO_REPLY: &str = "offline echo";

/// The stderr line whenever the offline echo replaces the agent's model.
const OFFLINE_ECHO_NOTICE: &str = "offline echo: model calls are answered locally";

/// The stderr line when [`OFFLINE_ECHO_ENV`] is set but not honored (a
/// release build without `--offline-echo`).
const OFFLINE_ECHO_IGNORED_NOTICE: &str =
    "offline echo: HARW_OFFLINE_ECHO is ignored in a release build without --offline-echo";

/// Decides whether the offline echo replaces the embedded agent's model.
///
/// # Description
/// An environment variable alone must not silently change what a
/// distributed binary does: [`OFFLINE_ECHO_ENV`] is honored only in a
/// build with `debug_assertions` (tests and dev builds, where the e2e tests
/// set it on `CARGO_BIN_EXE_harw-agent-runner`). The explicit
/// `--offline-echo` flag enables the echo in every build, with the
/// variable's text as reply when set.
///
/// - `env_set` (`bool`): [`OFFLINE_ECHO_ENV`] is present.
/// - `flag` (`bool`): `--offline-echo` was given.
/// - `debug` (`bool`): `cfg!(debug_assertions)`.
#[must_use]
pub fn offline_echo_enabled(env_set: bool, flag: bool, debug: bool) -> bool {
    flag || (env_set && debug)
}

pub(crate) enum ChildBrokerDeployment {
    Disabled,
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    MountedAttempt,
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    Enabled {
        mode: crate::brokered_child::WorkerMode,
        model_export: bool,
        project_export: Option<harw_runtime::deployment::worker_project::WorkerProjectPolicy>,
    },
}

/// Resolves deployment policy before any job-backed child can start.
pub(crate) fn configured_child_broker(
    agent: &EmbeddedAgent,
) -> Result<ChildBrokerDeployment, RunnerError> {
    let child_execution = agent.root_ir().binary.child_execution;
    match std::env::var("HARW_EMBEDDED_CHILD_TRANSPORT_PROFILE").as_deref() {
        Err(std::env::VarError::NotPresent) => Ok(ChildBrokerDeployment::Disabled),
        Ok("local-broker") if child_execution != ChildExecution::Job => Err(RunnerError::Usage(
            "local-broker child transport requires job execution".to_owned(),
        )),
        Ok("local-broker") => {
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            {
                let mode =
                    crate::brokered_child::WorkerMode::from_deployment(&agent.digest().to_string())
                        .map_err(|error| RunnerError::Usage(error.to_string()))?;
                let model_export =
                    match std::env::var("HARW_EMBEDDED_CHILD_PROVIDER_EXPORT").as_deref() {
                        Err(std::env::VarError::NotPresent) => false,
                        Ok("text-v1") => true,
                        _ => {
                            return Err(RunnerError::Usage(
                                "unknown embedded child provider export configuration".into(),
                            ));
                        }
                    };
                let project_export = match std::env::var("HARW_EMBEDDED_CHILD_PROJECT_EXPORT") {
                    Err(std::env::VarError::NotPresent) => None,
                    Ok(raw) => Some(
                        harw_runtime::deployment::worker_project::WorkerProjectPolicy::parse(&raw)
                            .map_err(|error| RunnerError::Usage(error.to_string()))?,
                    ),
                    _ => {
                        return Err(RunnerError::Usage(
                            "invalid child project export configuration".into(),
                        ));
                    }
                };
                if (model_export || project_export.is_some())
                    && !matches!(&mode, crate::brokered_child::WorkerMode::RequiredNative(_))
                {
                    return Err(RunnerError::Usage(
                        "worker exports require an enrolled native LocalBroker worker".into(),
                    ));
                }
                if model_export && project_export.is_some() {
                    return Err(RunnerError::Usage(
                        "text model export cannot carry a project read tool".into(),
                    ));
                }
                Ok(ChildBrokerDeployment::Enabled {
                    mode,
                    model_export,
                    project_export,
                })
            }
            #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
            Err(RunnerError::Usage(
                "local-broker child transport is unavailable".to_owned(),
            ))
        }
        _ => Err(RunnerError::Usage(
            "unknown embedded child transport configuration".to_owned(),
        )),
    }
}

/// One runner invocation: the verified bundle, the embedded agent built
/// from it (with rights already narrowed by the command line), and the
/// parsed arguments.
pub struct RunnerContext {
    /// The verified bundle the embedded artifact decoded to (root IR plus
    /// the delegation closure's agent entries and payload pool).
    pub bundle: Bundle,
    /// The embedded agent: the bundle's root, with
    /// [`harw_runtime::embedded::EffectiveRights`] already narrowed by
    /// [`RunnerArgs::flags`].
    pub agent: Arc<EmbeddedAgent>,
    /// The parsed command line.
    pub args: RunnerArgs,
    /// Operator-configured transport, checked before dispatch.
    pub configured_transport: Option<harw_runtime::deployment::TransportProfile>,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "eop-local-broker")),
        allow(dead_code)
    )]
    pub(crate) brokered_children: ChildBrokerDeployment,
}

fn sdk_transport_profile(
    profile: harw_runtime::deployment::TransportProfile,
) -> harwness_sdk::TransportProfile {
    use harw_runtime::deployment::TransportProfile as Runtime;
    use harwness_sdk::TransportProfile as Sdk;
    match profile {
        Runtime::Offline => Sdk::Offline,
        Runtime::Client => Sdk::Client,
        Runtime::AgentOutbound => Sdk::AgentOutbound,
        Runtime::AgentPeer => Sdk::AgentPeer,
        Runtime::ClientGateway => Sdk::ClientGateway,
        Runtime::DualPlane => Sdk::DualPlane,
        Runtime::LocalBroker => Sdk::LocalBroker,
    }
}

fn compiled_ingress(
    interface: Interface,
    child: Option<&str>,
    assignment: &[String],
    selected: &str,
) -> Result<EmbeddedIngress, RunnerError> {
    if assignment.last().map(String::as_str) != Some(selected)
        || child.is_some_and(|id| id != selected)
        || (assignment.len() > 1 && child.is_none())
    {
        return Err(RunnerError::Usage("invalid selected agent assignment".into()));
    }
    // A standalone mounted worker may have a one-entry assignment. Its
    // validated child handoff still takes precedence over any CLI surface.
    if child.is_some() {
        return Ok(EmbeddedIngress::Child);
    }
    Ok(match interface {
        Interface::Cli | Interface::Repl => EmbeddedIngress::Cli,
        Interface::Mcp => EmbeddedIngress::Mcp,
        Interface::Http => EmbeddedIngress::Http,
        Interface::Tui => EmbeddedIngress::Tui,
    })
}

impl RunnerContext {
    /// The root agent's IR (the bundle's own copy, same value as
    /// `self.agent.root_ir()`).
    #[must_use]
    pub fn root_ir(&self) -> &AgentIr {
        self.agent.root_ir()
    }

    /// Builds the embedding SDK's entry point for this invocation:
    /// `Harwness::builder().embedded_at(self.agent.clone(), ingress)`, the current
    /// working directory, and — for a root process whose manifest chose the
    /// job-backed child execution (`[binary] child_execution`, `Job` by
    /// default) — a wired [`JobChildBackend`] (#22 wave 3C), so every child
    /// this run admits starts as its own job instead of in-process. Nothing
    /// else: the interface that runs the session sets its own approval
    /// handler, model overrides and event sink on top.
    ///
    /// # Description
    /// Nested child orchestrators use the same job backend, so the entire
    /// bundled delegation closure keeps process isolation at every depth.
    ///
    /// # Errors
    /// [`RunnerError::Sdk`] if [`harwness_sdk::HarwnessBuilder::build`]
    /// rejects the embedded agent (an SDK-level configuration problem, not a
    /// rights or artifact one — both of those already failed earlier);
    /// [`RunnerError::Io`] if the current working directory or the root
    /// space (for the job manager's state directory) cannot be resolved.
    pub fn harwness(&self) -> Result<Harwness, RunnerError> {
        self.builder()?.build().map_err(RunnerError::from)
    }

    /// The common [`HarwnessBuilder`] every interface starts from:
    /// `.embedded_at(self.agent.clone(), ingress)`, the current working directory, and
    /// the same conditional [`JobChildBackend`] wiring [`Self::harwness`]
    /// documents. `crate::iface::approval::build_harwness` uses this instead
    /// of repeating the wiring, then adds `.approval_handler_arc(..)` before
    /// `.build()`.
    ///
    /// # Errors
    /// See [`Self::harwness`].
    pub(crate) fn builder(&self) -> Result<HarwnessBuilder, RunnerError> {
        crate::require_standalone_role(self.root_ir())?;
        let cwd = std::env::current_dir().map_err(|source| RunnerError::Io {
            context: "read the current working directory",
            source,
        })?;
        let cwd = self
            .agent
            .worker_project_root()
            .map_err(RunnerError::Runtime)?
            .unwrap_or(cwd);
        let ingress = compiled_ingress(
            self.args.interface.unwrap_or(self.root_ir().binary.default_interface),
            self.args.child.as_deref(),
            self.agent.assignment(),
            self.agent.root_id(),
        )?;
        let mut builder = Harwness::builder()
            .embedded_at(Arc::clone(&self.agent), ingress)
            .embedded_transport(self.configured_transport.map(sdk_transport_profile))
            .cwd(cwd);
        // A single owner-mounted worker cannot delegate, initialize a job
        // backend, or substitute an ambient offline echo provider.
        if matches!(
            self.configured_transport,
            Some(
                harw_runtime::deployment::TransportProfile::AgentOutbound
                    | harw_runtime::deployment::TransportProfile::AgentPeer
            )
        ) {
            return Ok(builder);
        }
        #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
        if matches!(
            &self.brokered_children,
            ChildBrokerDeployment::MountedAttempt
        ) {
            builder = builder.child_backend(Arc::new(crate::brokered_child::MountedWorkerChildren));
        } else if self.root_ir().binary.child_execution == ChildExecution::Job {
            builder = builder.child_backend(self.job_child_backend()?);
        }
        #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
        if self.root_ir().binary.child_execution == ChildExecution::Job {
            builder = builder.child_backend(self.job_child_backend()?);
        }
        let env_reply = std::env::var(OFFLINE_ECHO_ENV).ok();
        if offline_echo_enabled(
            env_reply.is_some(),
            self.args.offline_echo,
            cfg!(debug_assertions),
        ) {
            self.notice_once(OFFLINE_ECHO_NOTICE);
            builder = builder
                .offline_echo(env_reply.unwrap_or_else(|| DEFAULT_OFFLINE_ECHO_REPLY.to_owned()));
        } else if env_reply.is_some() {
            self.notice_once(OFFLINE_ECHO_IGNORED_NOTICE);
        }
        Ok(builder)
    }

    /// Whether a human-facing notice may go to stderr for this invocation:
    /// not with `--json` (a machine reader), not in MCP stdio mode (the
    /// client owns the process's pipes) and not as a delegated `--child`
    /// (the parent already printed it). The resolved interface follows
    /// `crate::choose_interface`'s precedence: the `--interface` flag, else
    /// the manifest's default.
    fn notice_wanted(&self) -> bool {
        let interface = self
            .args
            .interface
            .unwrap_or(self.root_ir().binary.default_interface);
        crate::banner_wanted(&self.args, interface)
    }

    /// Prints `line` on stderr at most once per process (an interface such
    /// as `mcp`/`http` calls [`Self::builder`] once per request), and only
    /// when [`Self::notice_wanted`] allows it.
    fn notice_once(&self, line: &str) {
        static PRINTED: Once = Once::new();
        if self.notice_wanted() {
            PRINTED.call_once(|| eprintln!("{line}"));
        }
    }

    /// Builds the job-backed [`harw_core::child_backend::ChildBackend`] for
    /// [`Self::harwness`]: a [`harw_tool_job::JobManager`] rooted at the
    /// resolved root space's state directory (the same one an unset
    /// [`harwness_sdk::HarwnessBuilder::home`] would resolve to), with no
    /// notifier — the job's own progress reaches the parent through the
    /// child protocol frames [`crate::child::run_child`] writes, not through
    /// job notifications. It submits children on the configured execution
    /// path ([`harw_registry_defaults::profile::compiled_agent_sandbox_execution`])
    /// over the runner's canonical working directory (PL-97 E2b).
    ///
    /// # Errors
    /// [`RunnerError::Io`] if the root space cannot be resolved or the job
    /// manager's state directory cannot be created.
    pub(crate) fn job_child_backend(
        &self,
    ) -> Result<Arc<dyn harw_core::child_backend::ChildBackend>, RunnerError> {
        let home = harw_home::home_dir().map_err(|source| RunnerError::Io {
            context: "resolve the root space for the job-backed child backend",
            source: io::Error::other(source),
        })?;
        let retention = harw_runtime::job_wiring::home_job_record_retention(&home);
        let config = harw_tool_job::JobManagerConfig::new(home);
        let manager = harw_tool_job::JobManager::new(config, Arc::new(harw_tool_job::NoopNotifier))
            .map_err(|source| RunnerError::Io {
                context: "start the job manager for the job-backed child backend",
                source,
            })?;
        manager.set_record_retention(retention);
        // PL-97 E2b: the execution path of the embedded run's config and
        // the canonical root the parent run works on.
        let backend = JobChildBackend::new(manager, self.args.offline_echo)
            .with_parent(Arc::clone(&self.agent))
            .with_execution(harw_registry_defaults::profile::compiled_agent_sandbox_execution());
        let backend = match std::env::current_dir()
            .ok()
            .and_then(|cwd| child_workspace_root(&cwd))
        {
            Some(root) => backend.with_workspace_root(root),
            None => backend,
        };
        #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
        if let ChildBrokerDeployment::Enabled {
            mode,
            model_export,
            project_export,
        } = &self.brokered_children
        {
            return Ok(Arc::new(backend.with_brokered_worker(
                crate::brokered_child::BrokeredWorker {
                    mode: mode.clone(),
                    offline_echo: self.args.offline_echo,
                    model_export: *model_export,
                    project_export: project_export.clone(),
                    bundle_digest: self.agent.digest().to_string(),
                },
            )));
        }
        Ok(Arc::new(backend))
    }
}

/// The workspace root a job-backed child runs over (PL-97 E2b): the
/// canonical working directory of this runner, the same directory
/// [`RunnerContext::builder`] hands the session as its `cwd` and from which
/// the parent's own sandbox root is discovered.
///
/// # Description
/// The previous host submission let the child inherit exactly this
/// directory; the chain submission makes it the child's root and working
/// directory, so the child's own assembly discovers the same project.
/// `None` when it cannot be resolved to a directory: the backend then keeps
/// the previous host submission (logged once).
fn child_workspace_root(cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    cwd.canonicalize().ok().filter(|root| root.is_dir())
}

#[cfg(test)]
mod tests {
    use super::{EmbeddedIngress, Interface, child_workspace_root, compiled_ingress, offline_echo_enabled};

    /// PL-97 E2b: the job-backed child runs over the canonical working
    /// directory; a path that is no directory gives no root (host
    /// submission, logged once).
    #[test]
    fn test_context_child_workspace_root_is_the_canonical_cwd()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let nested = dir.path().join("work");
        std::fs::create_dir(&nested)?;
        let dotted = nested.join("..").join("work");
        assert_eq!(child_workspace_root(&dotted), Some(nested.canonicalize()?));
        let file = nested.join("file");
        std::fs::write(&file, b"")?;
        assert_eq!(child_workspace_root(&file), None);
        assert_eq!(child_workspace_root(&dir.path().join("missing")), None);
        Ok(())
    }

    /// PL-97 E2b: a compiled agent reads no `[sandbox]` table, so its
    /// child backend takes the configured default, the sandbox chain.
    #[test]
    fn test_context_child_backend_execution_is_the_config_default() {
        assert_eq!(
            harw_registry_defaults::profile::compiled_agent_sandbox_execution(),
            harw_tool_job::launcher::SandboxExecution::Chain
        );
    }

    #[test]
    fn compiled_ingress_preserves_transport_and_rejects_relabelled_children() {
        let root = ["root".to_owned()];
        for (interface, ingress) in [
            (Interface::Cli, EmbeddedIngress::Cli),
            (Interface::Repl, EmbeddedIngress::Cli),
            (Interface::Mcp, EmbeddedIngress::Mcp),
            (Interface::Http, EmbeddedIngress::Http),
            (Interface::Tui, EmbeddedIngress::Tui),
        ] {
            assert_eq!(compiled_ingress(interface, None, &root, "root").unwrap(), ingress);
            assert_eq!(compiled_ingress(interface, Some("root"), &root, "root").unwrap(), EmbeddedIngress::Child);
        }
        let path = ["root".to_owned(), "child".to_owned()];
        assert_eq!(compiled_ingress(Interface::Cli, Some("child"), &path, "child").unwrap(), EmbeddedIngress::Child);
        assert!(compiled_ingress(Interface::Cli, None, &path, "child").is_err());
        assert!(compiled_ingress(Interface::Cli, Some("other"), &path, "child").is_err());
        assert!(compiled_ingress(Interface::Cli, Some("root"), &path, "root").is_err());
        assert!(compiled_ingress(Interface::Cli, None, &[], "root").is_err());
    }

    #[test]
    fn test_offline_echo_truth_table() {
        // (env_set, flag, debug) -> enabled
        let table = [
            ((false, false, false), false),
            ((false, false, true), false),
            ((false, true, false), true),
            ((false, true, true), true),
            ((true, false, false), false),
            ((true, false, true), true),
            ((true, true, false), true),
            ((true, true, true), true),
        ];
        for ((env_set, flag, debug), expected) in table {
            assert_eq!(
                offline_echo_enabled(env_set, flag, debug),
                expected,
                "env_set={env_set} flag={flag} debug={debug}"
            );
        }
    }

    // `RunnerContext::harwness` needs a real `EmbeddedAgent`, which only
    // exists once `harw-runtime`'s `embedded` module (agent 3, wave 3) is
    // implemented; `crate::verify` and `crate::lib` tests build a
    // `RunnerContext` end to end from a fake artifact and cover this path
    // there instead of duplicating the fixture here.
}
