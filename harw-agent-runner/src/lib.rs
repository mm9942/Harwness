//! `harw-agent-runner`: the standalone binary a compiled agent artifact is
//! embedded into.
//!
//! # Responsibility
//! `harw-agent-compiler` builds one agent binary as `runner ‖ artifact ‖
//! footer` ([`harw_agent_artifact::embed`]): the generic `harw-agent-runner`
//! executable with the compiled agent's [`harw_agent_artifact::Artifact`]
//! appended. Starting that binary:
//!
//! 1. loads and verifies the embedded artifact, fail-closed
//!    ([`verify::load_from_current_exe`]/[`verify::load_from_bytes`]) —
//!    `--verify`/`--manifest`/`--capabilities`/`--version` answer from this
//!    step alone and never reach a session;
//! 2. narrows the manifest's rights by the command line's rights flags
//!    (`--deny-tool`/`--no-network`/`--read-only`/`--full-access`/
//!    `--max-tokens`) and builds the [`harw_runtime::EmbeddedAgent`], then
//!    probes the host once ([`harw_job_runtime::HostReport::probe`]) and
//!    runs runtime admission ([`admission::check`], PL-90) against the
//!    root agent's execution requirements: a refusal stops the start with
//!    [`RunnerError::Admission`] (`--allow-degraded` accepts unmet
//!    best-effort items, never `required` ones); `--requirements` prints
//!    the same check without starting;
//! 3. picks an interface ([`choose_interface`]: `--interface`, else the
//!    manifest's default, else its first) and hands it a
//!    [`context::RunnerContext`] built around that agent — or, with
//!    `--child`, hands the context to [`child::run_child`] instead.
//!
//! # Two ways in
//! [`run_from_current_exe`] (what `main` calls) reads the running
//! executable's own file and extracts the footer-embedded artifact.
//! [`run_embedded`] instead takes the artifact's bytes directly (e.g.
//! `include_bytes!` in a natively generated wrapper crate that links this
//! library) — same verification, no footer indirection.
//!
//! # Modules
//! | Module | Owner (wave 3) |
//! |---|---|
//! | [`args`], [`context`], [`error`], [`capabilities`], [`verify`], this file | agent 1 |
//! | [`iface::cli`], [`iface::repl`] | agent 4 |
//! | [`iface::mcp`] | agent 5 |
//! | [`iface::http`] | agent 6 |
//! | [`iface::tui`] | agent 7 |
//! | [`child`] | agent 8 |

#![forbid(unsafe_code)]

pub mod admission;
pub mod args;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
mod brokered_child;
mod child;
mod child_protocol;
pub mod context;
pub mod error;
pub mod job_child_backend;
#[cfg(all(
    target_os = "linux",
    any(
        feature = "eop-agent-outbound",
        feature = "eop-agent-peer",
        feature = "eop-dual-plane"
    )
))]
mod network_worker;
#[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
mod worker_model;

pub mod capabilities;
pub mod iface;
pub mod verify;

use std::process::ExitCode;
use std::sync::Arc;

use harw_agent_artifact::{Artifact, Bundle};
use harw_agent_dsl::ir_v2::{Binary, Interface};
use harw_runtime::EmbeddedAgent;

use args::RunnerArgs;
use context::RunnerContext;
use error::RunnerError;

/// Runs against an artifact already extracted from its own bytes: a
/// natively generated wrapper's `include_bytes!(..)`, not the currently
/// running executable's footer.
///
/// # Description
/// Reads `std::env::args()` (the program name is skipped) exactly like
/// [`run_from_current_exe`]; the only difference is where the artifact
/// bytes come from.
#[must_use]
pub fn run_embedded(artifact: &'static [u8]) -> ExitCode {
    run(|| verify::load_from_bytes(artifact), Launch::Ordinary)
}

/// Runs against the artifact embedded (by [`harw_agent_artifact::embed`])
/// at the end of the currently running executable. This is what
/// `harw-agent-runner`'s [`main`] calls.
#[must_use]
pub fn run_from_current_exe() -> ExitCode {
    run(verify::load_from_current_exe, Launch::Ordinary)
}

enum Launch {
    Ordinary,
    #[cfg(all(feature = "cli", feature = "tool-python-plan"))]
    Plan {
        session: harwness_sdk::SessionId,
        attachment: harw_runtime::python_plan::PlanAttachment,
    },
}

/// In-process entry for an authenticated host that owns a single local
/// compiled CLI assignment. Retain the PlanOwner until this call returns.
/// No argument, environment value or tool output can supply an attachment.
/// The normal runner entry points never synthesize an owner.
#[cfg(all(feature = "cli", feature = "tool-python-plan"))]
#[must_use]
pub fn run_embedded_with_plan(
    artifact: &'static [u8],
    session: harwness_sdk::SessionId,
    attachment: harw_runtime::python_plan::PlanAttachment,
) -> ExitCode {
    run(|| verify::load_from_bytes(artifact), Launch::Plan { session, attachment })
}

fn local_plan_request(args: &RunnerArgs) -> bool {
    !args.version && !args.capabilities && !args.manifest && !args.verify && !args.requirements
        && args.child.is_none() && args.child_protocol.is_none() && args.listen.is_none()
        && !args.flags.full_access
        && args.interface.is_none_or(|i| i == Interface::Cli)
}

/// Reports an error on stderr and returns its mapped exit code.
fn report_error(error: &RunnerError) -> ExitCode {
    eprintln!("harw-agent-runner: {error}");
    ExitCode::from(error.exit_code())
}

/// Whether [`run`] prints the one-line manifest banner (to stderr) before
/// handing over to `interface`. Skipped for:
/// - `--json`: a machine-reading caller gets nothing but the JSON it asked
///   for on stdout;
/// - `--child`: the parent owns the child's stdio (`child_protocol`), so a
///   stray human line is noise in its log;
/// - MCP over stdio (`mcp` without `--listen`): the MCP client owns the
///   process's stdio and typically logs stderr as server diagnostics.
///
/// A pure function so the policy is unit tested without an artifact.
pub(crate) fn banner_wanted(args: &RunnerArgs, interface: Interface) -> bool {
    if args.json || args.child.is_some() {
        return false;
    }
    !(interface == Interface::Mcp && args.listen.is_none())
}

/// Prints the one-line manifest banner to stderr, followed by one warning
/// line per requirement admission accepted degraded (`--allow-degraded`);
/// [`banner_wanted`] decides whether it is printed at all.
fn print_banner(ir: &harw_agent_dsl::ir_v2::AgentIr, admission: &admission::AdmissionReport) {
    eprintln!(
        "harw-agent-runner: {} v{} ({})",
        ir.id, ir.version.0, ir.specialization
    );
    for line in degraded_warnings(admission) {
        eprintln!("{line}");
    }
}

/// The banner's warning lines for a degraded admission (empty for a full
/// one). A pure function so the wording is unit tested.
pub(crate) fn degraded_warnings(admission: &admission::AdmissionReport) -> Vec<String> {
    admission
        .degraded
        .iter()
        .map(|finding| format!("harw-agent-runner: warning: running degraded: {finding}"))
        .collect()
}

/// Picks the interface to run, in the order the contract fixes: the
/// `--interface` flag, then the manifest's `[binary] default_interface`,
/// then the first entry of `[binary] interfaces` — checked against both the
/// manifest's allowed interfaces and the interfaces this runner build was
/// actually compiled with. A pure function so the precedence is unit
/// tested without an artifact.
///
/// # Errors
/// [`RunnerError::NoInterface`] if the manifest lists none and no flag was
/// given; [`RunnerError::UnknownInterface`] if the chosen interface is not
/// one `binary.interfaces` allows; [`RunnerError::NotCompiled`] if it is
/// allowed but this build lacks its feature.
pub fn choose_interface(
    flag: Option<Interface>,
    binary: &Binary,
    compiled: &[&str],
) -> Result<Interface, RunnerError> {
    let candidate = flag
        .or(Some(binary.default_interface))
        .or_else(|| binary.interfaces.first().copied())
        .ok_or(RunnerError::NoInterface)?;
    if !binary.interfaces.contains(&candidate) {
        return Err(RunnerError::UnknownInterface {
            requested: candidate.as_str().to_owned(),
            allowed: binary
                .interfaces
                .iter()
                .map(|interface| interface.as_str().to_owned())
                .collect(),
        });
    }
    if !compiled.contains(&candidate.as_str()) {
        return Err(RunnerError::NotCompiled {
            requested: candidate.as_str().to_owned(),
            compiled: compiled
                .iter()
                .map(|feature| (*feature).to_owned())
                .collect(),
        });
    }
    Ok(candidate)
}

/// Runs one interface module for `ctx.args.interface`'s resolved choice.
///
/// Each arm is compiled only behind its feature; the `not(feature = ..)`
/// twin exists solely so every [`Interface`] variant has a match arm
/// regardless of which features this build enables — [`choose_interface`]
/// already turned "not compiled in" into [`RunnerError::NotCompiled`]
/// before this function is ever reached, so that twin is unreachable at
/// run time.
fn dispatch(interface: Interface, ctx: RunnerContext) -> ExitCode {
    match interface {
        Interface::Cli => {
            #[cfg(feature = "cli")]
            {
                iface::cli::run(ctx)
            }
            #[cfg(not(feature = "cli"))]
            {
                let _ = ctx;
                unreachable!("choose_interface rejects an interface this build lacks")
            }
        }
        Interface::Repl => {
            #[cfg(feature = "repl")]
            {
                iface::repl::run(ctx)
            }
            #[cfg(not(feature = "repl"))]
            {
                let _ = ctx;
                unreachable!("choose_interface rejects an interface this build lacks")
            }
        }
        Interface::Mcp => {
            #[cfg(feature = "mcp")]
            {
                iface::mcp::run(ctx)
            }
            #[cfg(not(feature = "mcp"))]
            {
                let _ = ctx;
                unreachable!("choose_interface rejects an interface this build lacks")
            }
        }
        Interface::Http => {
            #[cfg(feature = "http")]
            {
                iface::http::run(ctx)
            }
            #[cfg(not(feature = "http"))]
            {
                let _ = ctx;
                unreachable!("choose_interface rejects an interface this build lacks")
            }
        }
        Interface::Tui => {
            #[cfg(feature = "tui")]
            {
                iface::tui::run(ctx)
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = ctx;
                unreachable!("choose_interface rejects an interface this build lacks")
            }
        }
    }
}

/// The standalone runner has no live local assignment owner. An embedded
/// child link, a transport mount or a full-access flag cannot replace one.
fn require_standalone_role(ir: &harw_agent_dsl::AgentIr) -> Result<(), RunnerError> {
    use harw_registry_defaults::profile::role_names::assigned_ancestry;
    if assigned_ancestry(&ir.id.name).is_some() || assigned_ancestry(&ir.specialization).is_some() {
        return Err(RunnerError::Usage(
            "assigned role requires the local session's live approval owner".into(),
        ));
    }
    Ok(())
}

/// The shared body of [`run_embedded`] and [`run_from_current_exe`]: parse
/// args, answer the no-session commands, then load, verify, narrow and
/// dispatch.
fn run(load: impl FnOnce() -> Result<(Artifact, Bundle), RunnerError>, launch: Launch) -> ExitCode {
    let args = match RunnerArgs::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => return report_error(&error),
    };

    let planned = !matches!(&launch, Launch::Ordinary);
    if planned && !local_plan_request(&args) {
        return report_error(&RunnerError::Usage(
            "a plan attachment requires one local CLI root without automatic approval".into(),
        ));
    }
    if args.version {
        return verify::run_version();
    }
    if args.capabilities {
        return match capabilities::render() {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(error) => report_error(&RunnerError::from(error)),
        };
    }
    if args.verify {
        return verify::run_verify(load, args.json);
    }
    if args.manifest {
        return match verify::run_manifest(load, args.json) {
            Ok(code) => code,
            Err(error) => report_error(&error),
        };
    }
    if args.requirements {
        return match admission::run_requirements(load, args.json, args.allow_degraded) {
            Ok(code) => code,
            Err(error) => report_error(&error),
        };
    }

    let (artifact, bundle) = match load() {
        Ok(pair) => pair,
        Err(error) => return report_error(&error),
    };
    let agent = match EmbeddedAgent::from_bundle(bundle.clone(), &artifact) {
        Ok(agent) => agent,
        Err(error) => return report_error(&RunnerError::Runtime(error)),
    };
    if let Err(error) = require_standalone_role(agent.root_ir()) {
        return report_error(&error);
    }
    if let Some(selected) = args.child.as_deref().and_then(|id| agent.agent_ir(id))
        && let Err(error) = require_standalone_role(selected)
    {
        return report_error(&error);
    }
    if let Err(error) = verify::check_linked_tools(&agent) {
        return report_error(&error);
    }
    if agent.root_ir().launch_contract.is_some_and(|policy| policy.needs_enforced_launch()) {
        return report_error(&RunnerError::Usage(
            "mandatory launch isolation requires an attested process owner".into(),
        ));
    }
    let agent = Arc::new(agent.with_flags(&args.flags));
    if planned && (agent.transport().is_some_and(|t|
        t.profile != harw_runtime::deployment::TransportProfile::Offline)
        || !agent.rights().tools.contains("py3.plan"))
    {
        return report_error(&RunnerError::Usage(
            "a plan attachment requires a local artifact with an active py3.plan grant".into(),
        ));
    }

    // Runtime admission (PL-90): one side-effect-free host probe, checked
    // against the root's requirements (which union every embedded child),
    // before any interface or child protocol starts.
    let host = harw_job_runtime::HostReport::probe();
    let admitted = match admission::check(&agent.root_ir().requirements, &host, args.allow_degraded)
    {
        Ok(report) => report,
        Err(refused) => return report_error(&RunnerError::Admission(refused)),
    };
    for finding in &admitted.degraded {
        tracing::warn!(item = %finding.item, "admitted degraded: {finding}");
    }

    #[cfg(all(
        target_os = "linux",
        any(
            feature = "eop-agent-outbound",
            feature = "eop-agent-peer",
            feature = "eop-dual-plane"
        )
    ))]
    if agent.transport().is_some_and(|manifest| {
        use harw_runtime::deployment::TransportProfile;
        matches!(
            manifest.profile,
            TransportProfile::AgentOutbound | TransportProfile::AgentPeer
        )
    }) {
        return match network_worker::run(agent, bundle, args) {
            Ok(code) => code,
            Err(error) => report_error(&error),
        };
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    let (configured_transport, brokered_children) = if args.child_protocol.as_deref()
        == Some(brokered_child::BOOTSTRAP_PROTOCOL)
    {
        use harw_runtime::deployment::TransportProfile;
        let selected =
            match harw_runtime::deployment::selected_deployed_transport(agent.transport()) {
                Ok(selected) => selected,
                Err(error) => return report_error(&RunnerError::Transport(error)),
            };
        match selected {
            Some(TransportProfile::LocalBroker)
                if args.child.as_deref() != Some(agent.root_id())
                    || agent.agent_ids().count() != 1 =>
            {
                return report_error(&RunnerError::Usage(
                    "a LocalBroker mount requires the exact standalone worker artifact".to_owned(),
                ));
            }
            None | Some(TransportProfile::Offline | TransportProfile::LocalBroker) => {}
            Some(_) => {
                return report_error(&RunnerError::Usage(
                    "deployed profile cannot serve a local worker".to_owned(),
                ));
            }
        }
        (selected, context::ChildBrokerDeployment::MountedAttempt)
    } else {
        match local_startup_transport(&agent) {
            Ok(transport) => transport,
            Err(error) => return report_error(&error),
        }
    };
    #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
    let (configured_transport, brokered_children) = match local_startup_transport(&agent) {
        Ok(transport) => transport,
        Err(error) => return report_error(&error),
    };

    // No banner in `--child` mode (see `banner_wanted`): the interface is
    // not chosen there, so the check is `args.child` alone.
    if let Some(child_id) = args.child.clone() {
        let ctx = RunnerContext {
            bundle,
            agent,
            args,
            configured_transport,
            brokered_children,
        };
        return child::run_child(ctx, &child_id);
    }

    let interface = match choose_interface(
        args.interface,
        &agent.root_ir().binary,
        &capabilities::compiled_interfaces(),
    ) {
        Ok(interface) => interface,
        Err(error) => return report_error(&error),
    };
    if banner_wanted(&args, interface) {
        print_banner(agent.root_ir(), &admitted);
    }
    let ctx = RunnerContext {
        bundle,
        agent,
        args,
        configured_transport,
        brokered_children,
    };
    match launch {
        Launch::Ordinary => dispatch(interface, ctx),
        #[cfg(all(feature = "cli", feature = "tool-python-plan"))]
        Launch::Plan { session, attachment } => {
            if interface != Interface::Cli
                || !matches!(ctx.configured_transport, None | Some(harw_runtime::deployment::TransportProfile::Offline))
            {
                return report_error(&RunnerError::Usage("plan attachment requires a local CLI".into()));
            }
            iface::cli::run_with_session(ctx, move |host| host.session_with_plan(&session, attachment))
        }
    }
}

fn local_startup_transport(
    agent: &EmbeddedAgent,
) -> Result<
    (
        Option<harw_runtime::deployment::TransportProfile>,
        context::ChildBrokerDeployment,
    ),
    RunnerError,
> {
    let configured = harw_runtime::deployment::admit_deployed_local_transport(agent.transport())
        .map_err(RunnerError::Transport)?;
    Ok((configured, context::configured_child_broker(agent)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_dsl::ir_v2::{Binary, ChildExecution, Interface};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn binary(interfaces: &[Interface], default_interface: Interface) -> Binary {
        Binary {
            name: "demo".to_owned(),
            interfaces: interfaces.to_vec(),
            default_interface,
            child_execution: ChildExecution::Job,
        }
    }

    #[test]
    fn assigned_roles_require_live_owner_even_after_relabeling() -> TestResult {
        use harw_registry_defaults::profile::role_names::{
            ASSIGNED_READ_SUPERVISOR, ASSIGNED_READER, ROOT_ORCHESTRATOR,
        };
        let now = harw_agent_compiler::CompilerOptions::default().now;
        let roles = harw_registry_defaults::embedded_agents::builtin_agent_irs(now)?;
        let root = roles.get(ROOT_ORCHESTRATOR).ok_or("root")?;
        assert!(require_standalone_role(root).is_ok());
        for name in [ASSIGNED_READER, ASSIGNED_READ_SUPERVISOR] {
            let reserved = roles.get(name).ok_or("reserved role")?;
            assert!(require_standalone_role(reserved).is_err());
            let mut alias = reserved.clone();
            alias.specialization.clone_from(&root.specialization);
            assert!(require_standalone_role(&alias).is_err());
            let mut spoof = root.clone();
            spoof.specialization.clone_from(&reserved.specialization);
            assert!(require_standalone_role(&spoof).is_err());
        }
        Ok(())
    }

    #[test]
    fn plan_launch_cannot_fall_back_to_inspection_child_or_unattended_approval() -> TestResult {
        assert!(local_plan_request(&RunnerArgs::default()));
        for args in [
            vec!["--verify"], vec!["--version"], vec!["--manifest"],
            vec!["--capabilities"], vec!["--requirements"], vec!["--full-access"],
            vec!["--interface", "http"],
            vec!["--interface", "tui"], vec!["--interface", "mcp"],
            vec!["--interface", "repl"], vec!["--listen", "127.0.0.1:8000"],
        ] {
            assert!(!local_plan_request(&RunnerArgs::parse(args)?));
        }
        let child = RunnerArgs { child: Some("selected".into()), ..RunnerArgs::default() };
        assert!(!local_plan_request(&child));
        Ok(())
    }

    #[test]
    fn test_flag_wins_over_manifest_default() -> TestResult {
        let manifest = binary(&[Interface::Cli, Interface::Mcp], Interface::Cli);
        let chosen = choose_interface(Some(Interface::Mcp), &manifest, &["cli", "mcp"])?;
        assert_eq!(chosen, Interface::Mcp);
        Ok(())
    }

    #[test]
    fn test_falls_back_to_manifest_default_interface() -> TestResult {
        let manifest = binary(&[Interface::Cli, Interface::Mcp], Interface::Mcp);
        let chosen = choose_interface(None, &manifest, &["cli", "mcp"])?;
        assert_eq!(chosen, Interface::Mcp);
        Ok(())
    }

    #[test]
    fn test_falls_back_to_first_interface_without_a_flag_or_default() -> TestResult {
        // `Binary::default_interface` is not `Option` in practice, but the
        // precedence chain still falls through to the first entry if a
        // caller ever constructs one outside that invariant.
        let manifest = binary(&[Interface::Repl, Interface::Cli], Interface::Repl);
        let chosen = choose_interface(None, &manifest, &["repl", "cli"])?;
        assert_eq!(chosen, Interface::Repl);
        Ok(())
    }

    #[test]
    fn test_rejects_an_interface_the_manifest_does_not_allow() {
        let manifest = binary(&[Interface::Cli], Interface::Cli);
        let error = choose_interface(Some(Interface::Http), &manifest, &["cli", "http"]);
        assert!(matches!(error, Err(RunnerError::UnknownInterface { .. })));
    }

    #[test]
    fn test_rejects_an_interface_this_build_lacks() {
        let manifest = binary(&[Interface::Cli, Interface::Http], Interface::Cli);
        let error = choose_interface(Some(Interface::Http), &manifest, &["cli"]);
        assert!(matches!(error, Err(RunnerError::NotCompiled { .. })));
    }

    #[test]
    fn test_no_interface_display_names_the_problem() {
        let error = RunnerError::NoInterface;
        assert!(error.to_string().contains("no interface"));
    }

    // ── banner_wanted ────────────────────────────────────────────────────

    #[test]
    fn test_banner_is_printed_for_human_interfaces() {
        let args = RunnerArgs::default();
        for interface in [
            Interface::Cli,
            Interface::Repl,
            Interface::Http,
            Interface::Tui,
        ] {
            assert!(banner_wanted(&args, interface), "{interface:?}");
        }
    }

    #[test]
    fn test_banner_is_skipped_for_json() {
        let args = RunnerArgs {
            json: true,
            ..RunnerArgs::default()
        };
        assert!(!banner_wanted(&args, Interface::Cli));
    }

    #[test]
    fn test_banner_is_skipped_for_mcp_over_stdio() {
        assert!(!banner_wanted(&RunnerArgs::default(), Interface::Mcp));
    }

    #[test]
    fn test_banner_is_printed_for_mcp_with_listen() {
        let args = RunnerArgs {
            listen: Some("127.0.0.1:8787".to_owned()),
            ..RunnerArgs::default()
        };
        assert!(banner_wanted(&args, Interface::Mcp));
    }

    #[test]
    fn test_degraded_warnings_name_each_item() {
        assert!(degraded_warnings(&admission::AdmissionReport::default()).is_empty());
        let report = admission::AdmissionReport {
            degraded: vec![admission::AdmissionFinding {
                item: "sandbox.network".to_owned(),
                required: "best_effort".to_owned(),
                available: "not_enforced".to_owned(),
                overridable: true,
                message: "sandbox network: best_effort, but this host reaches only `not_enforced`"
                    .to_owned(),
            }],
        };
        let lines = degraded_warnings(&report);
        assert_eq!(lines.len(), 1);
        assert!(
            lines
                .iter()
                .all(|line| line.contains("warning: running degraded: sandbox network")),
            "{lines:?}"
        );
    }

    #[test]
    fn test_banner_is_skipped_in_child_mode() {
        let args = RunnerArgs {
            child: Some("parent-1".to_owned()),
            child_protocol: Some("v1".to_owned()),
            ..RunnerArgs::default()
        };
        assert!(!banner_wanted(&args, Interface::Cli));
        assert!(!banner_wanted(&args, Interface::Http));
    }
}
