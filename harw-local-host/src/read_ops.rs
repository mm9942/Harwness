//! Command adapters for the in-process phone host: read-only operations over
//! the session's configuration, and `/compact`, `/budget`, `/agent grants` and
//! `/agent revoke`, which the session host runs itself with the caller's own
//! capabilities.

use std::path::PathBuf;
use std::sync::Arc;

use harw_authority::PermissionRequest;
use harw_operations::adapter::command::CommandAdapter;
use harw_operations::operation::{
    RemoteCap, RemoteEffect, RemoteGrant, RemoteInvocation, RemoteRefusal, RemoteSlice,
};
use harw_operations::registry::OperationRegistry;
use harw_operations::{OpContext, ServiceMap};
use harw_ops::command_meta::{
    HintView, RemoteCommandView, RemoteResolved, command_list_rev, parse_remote_line,
    remote_command_list, resolve_remote,
};
use harw_protocol::session_wire::{
    CatalogGetParams, CatalogResult, CommandEffect, CommandEntry, CommandHint, CommandOrigin,
    CommandRunParams, CommandRunResult, CommandsListParams, CommandsListResult, ConfigGetParams,
    ConfigGetResult, ConfigResetParams, ConfigSetParams, MAX_CLIENT_MSG_ID_BYTES, SecretPutParams,
    SecretPutResult, StepUpCancelParams, StepUpConfirmParams, refusal_codes,
};
use harw_runtime::RuntimeSpec;
use harw_session_driver::DriverBridgeError;
use harw_session_host::driver::DriverFuture;
use harw_session_host::ops::session_command_action;
use harw_session_host::{
    ClientIdentity, HostError, OpsCaller, OpsPort, OpsRun, OpsSession, SessionAction,
};
use harw_types::{ApprovalActor, AuthStrength, PermissionTier, TrustZone, TurnId};

use crate::{SessionCwdResolver, session_workdir};

// Explicit allowlist of shared operations with a faithful read-only config
// context. Live controller operations stay unadvertised until that seam exists.
const FORMS: &[(&str, &[&str])] = &[
    ("/model", &["list"]),
    ("/models", &["show"]),
    ("/models", &["list"]),
    ("/models", &["image", "show"]),
    ("/models", &["worker"]),
    ("/skills", &["list"]),
];

/// Commands the session host runs at the hosted session. They read no
/// configuration and open no folder, and the host checks the capability again.
/// Of `/agent` only the temporary rights: `session_command_action` leaves its
/// other forms out.
const SESSION_ROUTES: &[&str] = &["/compact", "/budget", "/agent"];

pub(crate) struct PhoneReadOps {
    owner: ApprovalActor,
    pub(crate) spec: RuntimeSpec,
    session_cwd: Option<SessionCwdResolver>,
    /// Transcript root; its metadata says whether a session names a folder.
    sessions_root: PathBuf,
    adapters: Vec<CommandAdapter>,
}

impl PhoneReadOps {
    pub(crate) fn new(
        owner: ApprovalActor,
        spec: RuntimeSpec,
        session_cwd: Option<SessionCwdResolver>,
        sessions_root: PathBuf,
    ) -> Self {
        let mut registry = OperationRegistry::new();
        harw_ops::register_all(&mut registry);
        let adapters = registry
            .iter()
            .flat_map(|operation| CommandAdapter::from_operation(Arc::clone(operation)))
            .filter(|adapter| {
                FORMS.iter().any(|(route, _)| *route == adapter.path())
                    || SESSION_ROUTES.contains(&adapter.path())
            })
            .collect();
        Self {
            owner,
            spec,
            session_cwd,
            sessions_root,
            adapters,
        }
    }

    /// The connection of the local owner itself, with at least `observe`.
    pub(crate) fn admit_owner(&self, caller: &OpsCaller) -> Result<(), HostError> {
        let identity = &caller.identity;
        if !caller.granted.observe
            || identity.zone != TrustZone::Local
            || identity.strength != AuthStrength::PeerCredential
            || identity.tenant.is_some()
            || identity.device.is_some()
            || identity.authenticated_node.is_some()
            || identity.agent.is_some()
            || identity.actor != self.owner
        {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(crate) fn admit(
        &self,
        caller: &OpsCaller,
        session: Option<OpsSession>,
    ) -> Result<OpsSession, HostError> {
        self.admit_owner(caller)?;
        session
            .filter(|session| session.hosted)
            .ok_or(HostError::NotFound)
    }

    /// The runtime of `session`: the folder the core itself would run in, or
    /// the same refusal.
    pub(crate) fn session_spec(&self, session: &OpsSession) -> Result<RuntimeSpec, HostError> {
        let mut spec = self.spec.clone();
        spec.cwd = session_workdir(
            &self.sessions_root,
            &session.session_id,
            self.session_cwd
                .as_ref()
                .and_then(|cwd| cwd(&session.session_id)),
            &self.spec.cwd,
        )
        .map_err(|error| match error {
            DriverBridgeError::Runtime(reason) => HostError::Denied(reason),
            _ => unavailable(),
        })?;
        Ok(spec)
    }

    fn resolve_read(&self, line: &str) -> Option<RemoteResolved<'_>> {
        let resolved = resolve_remote(&self.adapters, line, &observe_grant()).ok()?;
        let verb = resolved.verb;
        if verb.stepup
            || verb.cap != RemoteCap::Observe
            || verb.slice != RemoteSlice::Read
            || verb.effect != RemoteEffect::Applied
            || !FORMS.iter().any(|(route, args)| {
                *route == resolved.adapter.path()
                    && resolved
                        .args
                        .iter()
                        .map(String::as_str)
                        .eq(args.iter().copied())
            })
        {
            return None;
        }
        Some(resolved)
    }

    /// The session action of `line`, `None` when it is no session command or
    /// the caller may not run it.
    fn resolve_session(
        &self,
        caller: &OpsCaller,
        line: &str,
    ) -> Option<Result<SessionAction, String>> {
        let resolved = resolve_remote(&self.adapters, line, &caller_grant(caller)).ok()?;
        let path = resolved.adapter.path();
        if !SESSION_ROUTES.contains(&path)
            || resolved.verb.stepup
            || !matches!(
                resolved.verb.slice,
                RemoteSlice::Read | RemoteSlice::Session
            )
        {
            return None;
        }
        session_command_action(path, &resolved.args)
    }

    /// Why the caller may not take a temporary right back. Only this command
    /// names the missing right; the others are plainly not available.
    fn revoke_refusal(&self, caller: &OpsCaller, line: &str) -> Option<RemoteRefusal> {
        let parsed = parse_remote_line(line).ok()?;
        if parsed.name != "agent" || parsed.args.first().map(String::as_str) != Some("revoke") {
            return None;
        }
        resolve_remote(&self.adapters, line, &caller_grant(caller))
            .err()
            .filter(|refusal| {
                matches!(
                    refusal,
                    RemoteRefusal::MissingCap { .. } | RemoteRefusal::TierTooLow { .. }
                )
            })
    }

    /// The session commands as far as the caller may run them.
    fn session_views(&self, caller: &OpsCaller) -> Vec<RemoteCommandView> {
        let grant = caller_grant(caller);
        let mut views = remote_command_list(&self.adapters, &grant);
        views.retain_mut(|view| {
            if !view.remote || !view.available {
                return false;
            }
            match view.name.as_str() {
                "compact" => view.usage = "/compact".to_owned(),
                "budget" if grant.control => {
                    view.usage = "/budget [show | set rounds|tokens|minutes|agents|compact=\
                                  <Zahl|default> | reset]"
                        .to_owned();
                }
                "budget" => {
                    view.usage = "/budget show".to_owned();
                    view.permission = PermissionTier::Observer;
                }
                // The other forms of the family are not served here.
                "agent" => {
                    view.subcommands.retain(|hint| {
                        hint.name == "grants" || (grant.control && hint.name == "revoke")
                    });
                    if grant.control {
                        view.usage = "/agent grants | /agent revoke <id> [Begründung]".to_owned();
                    } else {
                        view.usage = "/agent grants".to_owned();
                        view.permission = PermissionTier::Observer;
                    }
                }
                _ => return false,
            }
            true
        });
        views
    }
}

/// What the authenticated connection may do; nothing here comes from a request.
fn caller_grant(caller: &OpsCaller) -> RemoteGrant {
    RemoteGrant {
        observe: caller.granted.observe,
        steer: caller.granted.steer,
        control: caller.granted.control,
        tier: caller.tier,
    }
}

fn observe_grant() -> RemoteGrant {
    RemoteGrant {
        observe: true,
        steer: false,
        control: false,
        tier: PermissionTier::Observer,
    }
}

pub(crate) fn unavailable() -> HostError {
    HostError::Denied("Only scoped read commands are available on this device".to_owned())
}

fn deny<'a, T: Send + 'a>() -> DriverFuture<'a, T> {
    Box::pin(async { Err(unavailable()) })
}

fn refused(code: &str, text: &str) -> OpsRun {
    OpsRun::Done(CommandRunResult {
        ok: false,
        text: text.to_owned(),
        data: None,
        effect: CommandEffect::Refused,
        reason_code: Some(code.to_owned()),
        stepup: None,
    })
}

impl OpsPort for PhoneReadOps {
    fn stepup_enabled(&self) -> bool {
        false
    }

    fn commands_list(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        _params: CommandsListParams,
    ) -> DriverFuture<'_, CommandsListResult> {
        Box::pin(async move {
            self.admit(&caller, session)?;
            let mut views = remote_command_list(&self.adapters, &observe_grant());
            views.retain_mut(|view| {
                let forms = FORMS
                    .iter()
                    .filter_map(|(route, args)| {
                        if route.strip_prefix('/') != Some(view.name.as_str()) {
                            return None;
                        }
                        let args = args.join(" ");
                        let line = format!("{route} {args}");
                        self.resolve_read(&line).map(|_| (args, line))
                    })
                    .collect::<Vec<_>>();
                if forms.is_empty() || !view.remote || !view.available {
                    return false;
                }
                view.usage = forms
                    .iter()
                    .map(|(_, line)| line.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ");
                // Embedded catalogue hints enumerate the exact zero-argument forms,
                // not the full desktop usages for the same family.
                view.subcommands = forms
                    .into_iter()
                    .map(|(name, _)| {
                        let summary = view
                            .subcommands
                            .iter()
                            .find(|hint| hint.name == name && hint.args.is_empty())
                            .map(|hint| hint.summary.clone())
                            .unwrap_or_default();
                        HintView {
                            name,
                            args: String::new(),
                            summary,
                        }
                    })
                    .collect();
                view.permission = PermissionTier::Observer;
                true
            });
            views.extend(self.session_views(&caller));
            views.sort_by(|a, b| a.name.cmp(&b.name));
            let rev = format!("{:016x}", command_list_rev(&views));
            let commands = views
                .into_iter()
                .map(|view| CommandEntry {
                    name: view.name,
                    aliases: view.aliases,
                    summary: view.summary,
                    usage: view.usage,
                    domain: view.domain.as_str().to_owned(),
                    permission: view.permission,
                    busy: view.busy.to_owned(),
                    origin: CommandOrigin::Operation,
                    remote: view.remote,
                    available: view.available,
                    reason: view.reason,
                    reason_code: view.reason_code.map(str::to_owned),
                    subcommands: view
                        .subcommands
                        .into_iter()
                        .map(|hint| CommandHint {
                            name: hint.name,
                            args: hint.args,
                            summary: hint.summary,
                        })
                        .collect(),
                })
                .collect();
            Ok(CommandsListResult { commands, rev })
        })
    }

    fn command_run(
        &self,
        caller: OpsCaller,
        session: Option<OpsSession>,
        params: CommandRunParams,
    ) -> DriverFuture<'_, OpsRun> {
        Box::pin(async move {
            let session = self.admit(&caller, session)?;
            if params.client_msg_id.is_empty()
                || params.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
                || params.client_msg_id.chars().any(char::is_control)
            {
                return Err(HostError::Protocol("Invalid command request ID".to_owned()));
            }
            match self.resolve_session(&caller, &params.line) {
                // The host answers these itself; `result` is never shown.
                Some(Ok(action)) => {
                    return Ok(OpsRun::Session {
                        action,
                        result: CommandRunResult {
                            ok: true,
                            text: String::new(),
                            data: None,
                            effect: CommandEffect::Staged,
                            reason_code: None,
                            stepup: None,
                        },
                    });
                }
                Some(Err(text)) => return Ok(refused(refusal_codes::OP_FAILED, &text)),
                None => {}
            }
            if let Some(refusal) = self.revoke_refusal(&caller, &params.line) {
                return Ok(refused(refusal.code(), &refusal.reason_de()));
            }
            let Some(resolved) = self.resolve_read(&params.line) else {
                return Ok(refused(
                    refusal_codes::NOT_AVAILABLE,
                    "Not a supported device read command",
                ));
            };
            let verb = resolved.verb;
            let spec = self.session_spec(&session)?;
            let (config, _) = harw_runtime::load_config(&spec).map_err(|_| {
                HostError::Storage("Cannot load the attached session configuration".to_owned())
            })?;
            let sandbox = harw_runtime::root_sandbox(spec.entry, &spec.cwd)
                .map_err(|_| unavailable())?
                .restrict(&PermissionRequest::empty());
            let mut services = ServiceMap::new();
            services.insert(Arc::new(config));
            services.insert(RemoteInvocation {
                grant: observe_grant(),
                verb,
            });
            // No agent controller, writer, secret port, network or executor is injected.
            // The fresh operation identity never enters chat history or a model request.
            let ctx = OpContext::new(session.session_id, TurnId::new(), sandbox, services);
            let result = match resolved.adapter.dispatch(&ctx, resolved.args).await {
                Ok(out) => OpsRun::Done(CommandRunResult {
                    ok: true,
                    text: out.text,
                    data: out.data,
                    effect: CommandEffect::Applied,
                    reason_code: None,
                    stepup: None,
                }),
                Err(_) => refused(
                    refusal_codes::OP_FAILED,
                    "Could not read the session configuration",
                ),
            };
            Ok(result)
        })
    }

    fn catalog_get(
        &self,
        _: OpsCaller,
        _: Option<OpsSession>,
        _: CatalogGetParams,
    ) -> DriverFuture<'_, CatalogResult> {
        deny()
    }

    fn config_get(&self, _: OpsCaller, _: ConfigGetParams) -> DriverFuture<'_, ConfigGetResult> {
        deny()
    }

    fn config_set(&self, _: OpsCaller, _: ConfigSetParams) -> DriverFuture<'_, CommandRunResult> {
        deny()
    }

    fn config_reset(
        &self,
        _: OpsCaller,
        _: ConfigResetParams,
    ) -> DriverFuture<'_, CommandRunResult> {
        deny()
    }

    fn secret_put(&self, _: OpsCaller, _: SecretPutParams) -> DriverFuture<'_, SecretPutResult> {
        deny()
    }

    fn stepup_confirm(
        &self,
        _: OpsCaller,
        _: StepUpConfirmParams,
    ) -> DriverFuture<'_, CommandRunResult> {
        deny()
    }

    fn stepup_cancel(&self, _: OpsCaller, _: StepUpCancelParams) -> DriverFuture<'_, ()> {
        deny()
    }

    fn connection_closed(&self, _: &ClientIdentity) {}
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use harw_protocol::session_wire::ClientCaps;
    use harw_runtime::EntryKind;
    use harw_types::{IngressSurface, SessionId, TenantId};

    use super::*;
    use crate::LocalOwner;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn owner() -> LocalOwner {
        LocalOwner::new("phone:owner", PermissionTier::Owner)
    }

    /// Paths that do not exist: a session command must not need them.
    fn phone_ops() -> PhoneReadOps {
        PhoneReadOps::new(
            owner().actor(),
            crate::runtime_spec(
                EntryKind::SessionHost,
                Path::new("/nonexistent/home"),
                Path::new("/nonexistent/workspace"),
                owner().principal(IngressSurface::Tui),
            ),
            None,
            PathBuf::from("/nonexistent/sessions"),
        )
    }

    fn caller(granted: ClientCaps) -> OpsCaller {
        OpsCaller {
            identity: owner().identity(),
            granted,
            tier: harw_session_host::tier_for_caps(granted),
            profile_tenant: None,
            uia_stepup: false,
        }
    }

    fn session() -> Option<OpsSession> {
        Some(OpsSession {
            session_id: SessionId::new(),
            hosted: true,
            model: None,
        })
    }

    fn with_control() -> ClientCaps {
        ClientCaps {
            control: true,
            ..ClientCaps::OPERATE
        }
    }

    async fn run(ops: &PhoneReadOps, caller: OpsCaller, line: &str) -> Result<OpsRun, HostError> {
        let params = CommandRunParams {
            session_id: None,
            line: line.to_owned(),
            client_msg_id: "m-1".to_owned(),
        };
        ops.command_run(caller, session(), params).await
    }

    async fn list(ops: &PhoneReadOps, caller: OpsCaller) -> Result<Vec<CommandEntry>, HostError> {
        ops.commands_list(caller, session(), CommandsListParams::default())
            .await
            .map(|list| list.commands)
    }

    fn is_refused(run: &OpsRun, code: &str) -> bool {
        matches!(run, OpsRun::Done(result)
            if !result.ok && result.reason_code.as_deref() == Some(code))
    }

    #[tokio::test]
    async fn the_list_holds_the_read_forms_and_the_session_commands() -> TestResult {
        let hints = |entry: &CommandEntry| -> Vec<String> {
            entry
                .subcommands
                .iter()
                .map(|hint| hint.name.clone())
                .collect()
        };
        let ops = phone_ops();
        let commands = list(&ops, caller(with_control())).await?;
        let names: Vec<&str> = commands.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            ["agent", "budget", "compact", "model", "models", "skills"]
        );
        assert_eq!(
            commands[0].usage,
            "/agent grants | /agent revoke <id> [Begründung]"
        );
        assert_eq!(hints(&commands[0]), ["grants", "revoke"]);
        assert!(commands[1].usage.contains("set rounds"));
        assert_eq!(commands[2].usage, "/compact");
        // The old entries keep exactly their allowlisted forms.
        assert_eq!(commands[3].usage, "/model list");
        assert_eq!(
            commands[4].usage,
            "/models show | /models list | /models image show | /models worker"
        );
        assert_eq!(commands[5].usage, "/skills list");

        let commands = list(&ops, caller(ClientCaps::OBSERVE)).await?;
        let names: Vec<&str> = commands.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["agent", "budget", "model", "models", "skills"]);
        assert_eq!(commands[0].usage, "/agent grants");
        assert_eq!(hints(&commands[0]), ["grants"]);
        assert_eq!(commands[0].permission, PermissionTier::Observer);
        assert_eq!(commands[1].usage, "/budget show");
        assert_eq!(commands[1].permission, PermissionTier::Observer);
        Ok(())
    }

    #[tokio::test]
    async fn session_commands_become_actions_without_config_or_folder() -> TestResult {
        let ops = phone_ops();
        for (line, expected) in [
            ("/compact", SessionAction::Compact),
            ("/budget", SessionAction::ShowBudget),
            ("/budget show", SessionAction::ShowBudget),
            ("/budget reset", SessionAction::ResetBudget),
            ("/agent grants", SessionAction::ShowRights),
            (
                "/agent revoke right-1 zu breit",
                SessionAction::RevokeRight {
                    id: "right-1".to_owned(),
                    note: Some("zu breit".to_owned()),
                },
            ),
        ] {
            match run(&ops, caller(with_control()), line).await? {
                OpsRun::Session { action, .. } => assert_eq!(action, expected, "{line}"),
                other => return Err(format!("{line}: {other:?}").into()),
            }
        }
        assert!(matches!(
            run(&ops, caller(with_control()), "/budget set rounds=5").await?,
            OpsRun::Session {
                action: SessionAction::SetBudget(_),
                ..
            }
        ));
        let bad = run(&ops, caller(with_control()), "/budget set rounds=0").await?;
        assert!(is_refused(&bad, refusal_codes::OP_FAILED), "{bad:?}");
        let without_id = run(&ops, caller(with_control()), "/agent revoke").await?;
        assert!(
            is_refused(&without_id, refusal_codes::OP_FAILED),
            "{without_id:?}"
        );
        // Showing the rights needs no more than observing.
        assert!(matches!(
            run(&ops, caller(ClientCaps::OBSERVE), "/agent grants").await?,
            OpsRun::Session {
                action: SessionAction::ShowRights,
                ..
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn session_commands_need_their_capability_and_nothing_else_opens() -> TestResult {
        let ops = phone_ops();
        for (granted, line) in [
            (ClientCaps::OBSERVE, "/compact"),
            (ClientCaps::OBSERVE, "/budget reset"),
            (ClientCaps::OPERATE, "/budget set rounds=5"),
            (with_control(), "/compact now"),
            (with_control(), "/mode work"),
            (with_control(), "/model switch x"),
            (with_control(), "/stop"),
            (with_control(), "/agent"),
            (with_control(), "/agent list"),
            (with_control(), "/agent stop x"),
            (with_control(), "/agent grants x"),
            (with_control(), "/agent grant x"),
        ] {
            let result = run(&ops, caller(granted), line).await?;
            assert!(
                is_refused(&result, refusal_codes::NOT_AVAILABLE),
                "{line}: {result:?}"
            );
        }
        // Taking a right back names the missing right, never the arguments.
        for granted in [ClientCaps::OBSERVE, ClientCaps::OPERATE] {
            let result = run(&ops, caller(granted), "/agent revoke right-1").await?;
            assert!(is_refused(&result, "missing_cap"), "{result:?}");
            assert!(!format!("{result:?}").contains("right-1"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn only_the_local_owner_reaches_the_session_commands() {
        let ops = phone_ops();
        let mut other = caller(with_control());
        other.identity.actor = ApprovalActor::Operator {
            id: "someone".to_owned(),
        };
        let mut tenant = caller(with_control());
        tenant.identity.tenant = Some(TenantId::from_str("t"));
        let mut remote = caller(with_control());
        remote.identity.zone = TrustZone::Remote;
        for stranger in [other, tenant, remote] {
            assert!(matches!(
                run(&ops, stranger.clone(), "/compact").await,
                Err(HostError::Denied(_))
            ));
            assert!(matches!(
                list(&ops, stranger).await,
                Err(HostError::Denied(_))
            ));
        }
    }
}
