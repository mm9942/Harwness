//! Let an assistant read the setup state and prepare one change for the
//! operator. Nothing here applies, confirms, probes or approves anything, and
//! a proposal gives no permission. The application supplies the local state.

use std::sync::Arc;

use harw_operations::{
    ApprovalPolicy, OpArgsSchema, OpContext, OpError, OpFuture, OpInput, OpOutput, Operation,
    OperationCategory, OperationDomain, OperationMeta, PermissionTier, Surface,
};
use harw_protocol::uia::AssistantSetupStepId;
use harw_types::SessionId;
use serde::Deserialize;
use serde_json::Value;

/// The most bytes one answer may have. A longer one is refused, not cut.
const MAX_OUTPUT: usize = 16 * 1024;

/// One change which the operator may review. Every identifier has to exist in
/// the local configuration already.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupProposalRequest {
    SelectUia { definition: String },
    SelectModel { provider: String, model: String },
    CheckProvider { provider: String, model: String },
    CheckGateway,
    RepairStep { repair: AssistantSetupStepId },
}

/// Without a detail, because the cause may name a local path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupProposalError {
    /// Unknown, unsuitable or already in effect.
    Refused,
    /// The local state could not be read or the proposal not be stored.
    Unavailable,
}

/// The application supplies this from its local setup. Neither call may
/// change the configuration, contact a service or accept a confirmation.
pub trait SetupProposalService: Send + Sync {
    /// A bounded and redacted look at the setup.
    fn check(&self) -> Result<Value, SetupProposalError>;

    /// Keep one pending proposal for the operator. A new one replaces it.
    fn propose(&self, request: SetupProposalRequest) -> Result<Value, SetupProposalError>;
}

#[derive(Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
struct Check {}

#[derive(Deserialize, harw_macros::OpArgs)]
#[serde(deny_unknown_fields)]
struct Propose {
    /// One of select_uia, select_model, check_provider, check_gateway, repair_step.
    kind: String,
    /// Only for select_uia. An installed definition from setup.check.
    definition: Option<String>,
    /// Only for select_model and check_provider. A provider from setup.check.
    provider: Option<String>,
    /// Only for select_model and check_provider. A model of that provider from setup.check.
    model: Option<String>,
    /// Only for repair_step. One of protect_home, gateway_service, tools_mcp, web_access.
    repair_step: Option<String>,
}

impl Propose {
    fn request(self) -> Option<SetupProposalRequest> {
        // Missing and superfluous identifiers are refused alike.
        match (
            self.kind.as_str(),
            self.definition,
            self.provider,
            self.model,
            self.repair_step,
        ) {
            ("select_uia", Some(definition), None, None, None) => {
                Some(SetupProposalRequest::SelectUia { definition })
            }
            ("select_model", None, Some(provider), Some(model), None) => {
                Some(SetupProposalRequest::SelectModel { provider, model })
            }
            ("check_provider", None, Some(provider), Some(model), None) => {
                Some(SetupProposalRequest::CheckProvider { provider, model })
            }
            ("check_gateway", None, None, None, None) => Some(SetupProposalRequest::CheckGateway),
            ("repair_step", None, None, None, Some(step)) => {
                serde_json::from_value::<AssistantSetupStepId>(Value::String(step))
                    .ok()
                    .filter(|step| step.proposable_repair())
                    .map(|repair| SetupProposalRequest::RepairStep { repair })
            }
            _ => None,
        }
    }
}

fn invalid() -> OpError {
    OpError::InvalidArguments(
        "Only a listed kind with exactly its own identifiers is accepted.".into(),
    )
}

fn unavailable() -> OpError {
    OpError::NotAvailable("The local setup is not available to this session.".into())
}

struct SetupOperation {
    meta: OperationMeta,
    session: SessionId,
    service: Arc<dyn SetupProposalService>,
    propose: bool,
}

impl Operation for SetupOperation {
    fn meta(&self) -> &OperationMeta {
        &self.meta
    }

    fn run<'a>(&'a self, ctx: &'a OpContext, input: OpInput) -> OpFuture<'a> {
        Box::pin(async move {
            if !input.invocation.is_model_tool() || ctx.session_id() != &self.session {
                return Err(unavailable());
            }
            let args = input.invocation.json_args().clone();
            let request = if self.propose {
                let args: Propose = serde_json::from_value(args).map_err(|_| invalid())?;
                Some(args.request().ok_or_else(invalid)?)
            } else {
                if !args.is_null() {
                    serde_json::from_value::<Check>(args).map_err(|_| invalid())?;
                }
                None
            };
            // Local files and the service manager are read here.
            let service = Arc::clone(&self.service);
            let result = tokio::task::spawn_blocking(move || match request {
                Some(request) => service.propose(request),
                None => service.check(),
            })
            .await
            .map_err(|_| unavailable())?;
            let value = result.map_err(|error| match error {
                SetupProposalError::Refused => OpError::Execution(
                    "Not proposed. The target is unknown, unsuitable or already in effect.".into(),
                ),
                SetupProposalError::Unavailable => unavailable(),
            })?;
            let text = serde_json::to_string(&value).map_err(|_| unavailable())?;
            if text.len() > MAX_OUTPUT {
                return Err(OpError::Execution("The setup state is too large.".into()));
            }
            Ok(OpOutput {
                text,
                data: Some(value),
            })
        })
    }
}

/// `setup.check` and `setup.propose` for exactly this session. They are not
/// part of [`crate::register_all`]. The application adds them to the governed
/// work session of a personal assistant only.
#[must_use]
pub fn operations(
    session: SessionId,
    service: Arc<dyn SetupProposalService>,
) -> Vec<Arc<dyn Operation>> {
    let meta = |name, summary, permission, surface, schema| OperationMeta {
        name,
        summary,
        domain: OperationDomain::CatalogConfig,
        permission,
        surfaces: vec![surface],
        category: OperationCategory::System,
        args_schema: Some(schema),
        ..OperationMeta::default()
    };
    vec![
        Arc::new(SetupOperation {
            meta: meta(
                "setup.check",
                "Liest den redigierten Einrichtungsstand, den vorgemerkten Vorschlag und die vorschlagbaren Ziele. Prüft keine Verbindung und ändert nichts.",
                PermissionTier::Observer,
                Surface::ModelTool {
                    readonly: true,
                    approval: ApprovalPolicy::None,
                },
                Check::json_schema,
            ),
            session: session.clone(),
            service: Arc::clone(&service),
            propose: false,
        }),
        Arc::new(SetupOperation {
            meta: meta(
                "setup.propose",
                "Merkt nur einen befristeten Vorschlag vor und ersetzt den vorherigen. Es wird nichts angewendet: die Bedienperson prüft und genehmigt gesondert mit harw setup proposals und harw setup plan.",
                PermissionTier::Operator,
                Surface::ModelTool {
                    readonly: false,
                    approval: ApprovalPolicy::Always,
                },
                Propose::json_schema,
            ),
            session,
            service,
            propose: true,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::{ServiceMap, registry::OperationRegistry};
    use harw_types::{TenantId, TurnId, WorkspaceId};
    use serde_json::json;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    #[derive(Default)]
    struct Fake {
        checks: AtomicU64,
        proposed: Mutex<Vec<SetupProposalRequest>>,
    }

    impl SetupProposalService for Fake {
        fn check(&self) -> Result<Value, SetupProposalError> {
            self.checks.fetch_add(1, Ordering::Relaxed);
            Ok(json!({"version":1}))
        }

        fn propose(&self, request: SetupProposalRequest) -> Result<Value, SetupProposalError> {
            let refused = matches!(&request, SetupProposalRequest::SelectModel { model, .. }
                if model == "unknown");
            let large = matches!(&request, SetupProposalRequest::SelectModel { model, .. }
                if model == "large");
            self.proposed
                .lock()
                .map_err(|_| SetupProposalError::Unavailable)?
                .push(request);
            if refused {
                return Err(SetupProposalError::Refused);
            }
            if large {
                return Ok(json!("a".repeat(MAX_OUTPUT)));
            }
            Ok(json!({"state":"pending"}))
        }
    }

    struct Rig {
        ctx: OpContext,
        fake: Arc<Fake>,
        check: Arc<dyn Operation>,
        propose: Arc<dyn Operation>,
        _root: tempfile::TempDir,
    }

    fn rig(session: Option<SessionId>) -> TestResult<Rig> {
        let root = tempfile::tempdir().map_err(ctx("temporary root"))?;
        std::fs::create_dir_all(root.path().join("ws")).map_err(ctx("create workspace"))?;
        let tenant = TenantId::from_str("test-tenant");
        let workspace = WorkspaceId::from_str("ws");
        let registry = WorkspaceRegistry::build(
            root.path(),
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: std::path::PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("build workspace registry"))?;
        let binding = registry
            .resolve(&tenant, &workspace)
            .map_err(ctx("resolve workspace binding"))?;
        let own = SessionId::new();
        let fake = Arc::new(Fake::default());
        let mut operations = operations(session.unwrap_or_else(|| own.clone()), fake.clone());
        assert_eq!(operations.len(), 2);
        let propose = operations.pop().ok_or(TestError::Missing("propose"))?;
        let check = operations.pop().ok_or(TestError::Missing("check"))?;
        Ok(Rig {
            ctx: OpContext::new(
                own,
                TurnId::new(),
                SandboxSpec::from_resolved(binding, PermissionSet::empty()),
                ServiceMap::new(),
            ),
            fake,
            check,
            propose,
            _root: root,
        })
    }

    fn proposed(rig: &Rig) -> TestResult<Vec<SetupProposalRequest>> {
        Ok(rig
            .fake
            .proposed
            .lock()
            .map_err(ctx("recorded proposals"))?
            .clone())
    }

    #[tokio::test]
    async fn only_the_bound_model_session_reaches_the_local_setup() -> TestResult {
        let args = json!({"kind":"check_gateway"});
        let foreign = rig(Some(SessionId::new()))?;
        for (operation, args) in [
            (&foreign.check, json!({})),
            (&foreign.propose, args.clone()),
        ] {
            let result = operation.run(&foreign.ctx, OpInput::model_tool(args)).await;
            assert!(matches!(result, Err(OpError::NotAvailable(_))));
        }
        let own = rig(None)?;
        for operation in [&own.check, &own.propose] {
            for input in [
                OpInput::command("/setup", Vec::new()),
                OpInput::agent_tool("child", args.clone()),
            ] {
                assert!(operation.run(&own.ctx, input).await.is_err());
            }
        }
        for rig in [&foreign, &own] {
            assert_eq!(rig.fake.checks.load(Ordering::Relaxed), 0);
            assert!(proposed(rig)?.is_empty());
        }
        for args in [json!({}), Value::Null] {
            let output = own
                .check
                .run(&own.ctx, OpInput::model_tool(args))
                .await
                .map_err(ctx("setup.check"))?;
            assert_eq!(output.data, Some(json!({"version":1})));
        }
        assert_eq!(own.fake.checks.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[tokio::test]
    async fn every_kind_takes_exactly_its_own_identifiers() -> TestResult {
        let rig = rig(None)?;
        for args in [
            json!({"kind":"select_uia","definition":"fixture.agent@1","provider":null}),
            json!({"kind":"select_model","provider":"p","model":"m"}),
            json!({"kind":"check_provider","provider":"p","model":"m"}),
            json!({"kind":"check_gateway"}),
            json!({"kind":"repair_step","repair_step":"protect_home"}),
        ] {
            rig.propose
                .run(&rig.ctx, OpInput::model_tool(args))
                .await
                .map_err(ctx("setup.propose"))?;
        }
        let (provider, model) = ("p".to_owned(), "m".to_owned());
        let expected = vec![
            SetupProposalRequest::SelectUia {
                definition: "fixture.agent@1".to_owned(),
            },
            SetupProposalRequest::SelectModel {
                provider: provider.clone(),
                model: model.clone(),
            },
            SetupProposalRequest::CheckProvider { provider, model },
            SetupProposalRequest::CheckGateway,
            SetupProposalRequest::RepairStep {
                repair: AssistantSetupStepId::ProtectHome,
            },
        ];
        assert_eq!(proposed(&rig)?, expected);
        for args in [
            Value::Null,
            json!({}),
            json!({"kind":"apply"}),
            json!({"kind":"handoff"}),
            json!({"kind":"select_uia"}),
            json!({"kind":"select_model","provider":"p"}),
            json!({"kind":"select_model","provider":"p","model":"m","definition":"d"}),
            json!({"kind":"check_gateway","provider":"p"}),
            json!({"kind":"check_gateway","confirm":"token"}),
            json!({"kind":"check_gateway","url":"https://invalid.example"}),
            json!({"kind":"repair_step"}),
            json!({"kind":"repair_step","repair_step":"enroll_device"}),
            json!({"kind":"repair_step","repair_step":"onion_identity"}),
            json!({"kind":"repair_step","repair_step":"unknown"}),
        ] {
            let result = rig
                .propose
                .run(&rig.ctx, OpInput::model_tool(args.clone()))
                .await;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{args}"
            );
        }
        assert_eq!(proposed(&rig)?, expected);
        for model in ["unknown", "large"] {
            let args = json!({"kind":"select_model","provider":"p","model":model});
            let result = rig.propose.run(&rig.ctx, OpInput::model_tool(args)).await;
            assert!(matches!(result, Err(OpError::Execution(_))));
        }
        Ok(())
    }

    #[test]
    fn the_operations_stay_outside_the_basic_set_and_only_proposing_asks() -> TestResult {
        let rig = rig(None)?;
        assert_eq!(rig.check.meta().name, "setup.check");
        assert_eq!(
            rig.check.meta().surfaces,
            vec![Surface::ModelTool {
                readonly: true,
                approval: ApprovalPolicy::None,
            }]
        );
        assert_eq!(rig.propose.meta().name, "setup.propose");
        assert_eq!(
            rig.propose.meta().surfaces,
            vec![Surface::ModelTool {
                readonly: false,
                approval: ApprovalPolicy::Always,
            }]
        );
        let mut registry = OperationRegistry::new();
        crate::register_all(&mut registry);
        for name in ["setup.check", "setup.propose"] {
            assert!(registry.find_by_name(name).is_none());
        }
        Ok(())
    }
}
