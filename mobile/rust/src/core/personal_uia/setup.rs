//! Explicit owner-shared handoff. No local paths, command lines or credentials
//! cross the bridge. A missing handoff and a handoff without checks differ.
use super::{MobilePersonalUiaSettingsStatus as Status, MobilePersonalUiaVisit};

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetup {
    pub status: Status,
    pub grant_revision: Option<u64>,
    pub valid_for_millis: u64,
    pub checked_at: Option<String>,
    pub expires_at: Option<String>,
    pub handed_off_at: Option<String>,
    pub health: Option<MobilePersonalUiaSetupHealth>,
    pub proposal: Option<MobilePersonalUiaSetupProposal>,
    /// The setup plan of that computer. None means an older host or that this
    /// device may not read it, never an empty plan.
    #[uniffi(default = None)]
    pub steps: Option<MobilePersonalUiaSetupSteps>,
}

/// A comparison for a local operator. The enclosing view expires at the
/// earlier of the grant and proposal deadlines. There is no apply handle.
#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetupProposal {
    pub definition_id: String,
    pub config_revision: u64,
    pub review_key: String,
    pub replaces_selection: bool,
    pub personal_context_on_next_start: bool,
    /// None is the selection of this assistant.
    #[uniffi(default = None)]
    pub operation: Option<MobilePersonalUiaSetupOperation>,
    #[uniffi(default = None)]
    pub expires_at: Option<String>,
    /// Fixed text without identifiers for the operator of that computer. The
    /// app never runs it. None where this version has no command.
    #[uniffi(default = None)]
    pub command: Option<String>,
}

/// What a proposal other than the selection of this assistant would do.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaSetupOperation {
    SelectModel {
        provider: String,
        model: String,
        remote_processor: bool,
    },
    CheckProvider {
        provider: String,
        model: String,
        remote_processor: bool,
        sends_credential: bool,
    },
    CheckGateway,
    RepairStep {
        step: MobilePersonalUiaSetupStepId,
    },
    /// A step for which this version has no command.
    Unsupported,
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetupHealth {
    pub observed_at: String,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
    /// None means not checked or not sent, never healthy.
    #[uniffi(default = None)]
    pub extended: Option<MobilePersonalUiaSetupExtendedHealth>,
}

/// One further check at its observation. There is no apply handle.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaSetupHealthRow {
    pub check: MobilePersonalUiaSetupHealthCheck,
    pub state: MobilePersonalUiaSetupHealthState,
    pub reason: MobilePersonalUiaSetupHealthReason,
    /// Text for the operator of that computer, only for warn and fail. The
    /// app never runs it.
    pub command: Option<String>,
}

/// The further checks of one observation.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaSetupExtendedHealth {
    pub rows: Vec<MobilePersonalUiaSetupHealthRow>,
    pub expires_within: Option<MobilePersonalUiaSetupExpiry>,
    pub latest_version: Option<String>,
}

/// A closed copy of one protocol code. A new code there is a compile error here.
macro_rules! mirror {
    ($(#[$doc:meta])* $name:ident of $source:ident { $($code:ident,)+ }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
        pub enum $name {
            $($code,)+
        }

        #[cfg(feature = "onion")]
        impl From<harw_protocol::uia::$source> for $name {
            fn from(value: harw_protocol::uia::$source) -> Self {
                match value {
                    $(harw_protocol::uia::$source::$code => Self::$code,)+
                }
            }
        }
    };
}

mirror! {
    /// One step of the setup plan.
    MobilePersonalUiaSetupStepId of AssistantSetupStepId {
        ProtectHome,
        Bootstrap,
        SelectModel,
        SelectUia,
        CheckProvider,
        CheckGateway,
        CheckDevice,
        Handoff,
        GatewayService,
        OnionIdentity,
        EnrollDevice,
        DeviceMembership,
        ProvisionAssistant,
        MemorySpace,
        TrustProject,
        ToolsMcp,
        WebAccess,
    }
}

mirror! {
    /// The chosen scope of the plan.
    MobilePersonalUiaSetupTopology of AssistantSetupTopology {
        ThisComputer,
        ThisComputerWithGateway,
        PersonalAssistant,
        PersonalAssistantWithDevices,
    }
}

mirror! {
    /// `Unknown` means that the plan could not be read.
    MobilePersonalUiaSetupPlanState of AssistantSetupPlanState {
        NotStarted,
        Active,
        Complete,
        Cancelled,
        Stale,
        Unknown,
    }
}

mirror! {
    /// The local state of one step.
    MobilePersonalUiaSetupStepState of AssistantSetupStepState {
        Draft,
        Preflight,
        AwaitingInput,
        AwaitingApproval,
        Ready,
        Running,
        Verifying,
        Verified,
        Blocked,
        Failed,
        Uncertain,
        Skipped,
        Unsupported,
    }
}

mirror! {
    /// Why a step has its state.
    MobilePersonalUiaSetupStepReason of AssistantSetupStepReason {
        DependencyOpen,
        DependencySkipped,
        DependencyUnsupported,
        PlatformUnsupported,
        InputRequired,
        LocalCheckPending,
        LocalCheckFailed,
        AlreadySatisfied,
        ReceiptOnly,
        Drift,
        ProbeNegative,
        EffectObserved,
        OutcomeUnknown,
        ReceiptUnavailable,
    }
}

mirror! {
    /// What a step concerns.
    MobilePersonalUiaSetupStepTarget of AssistantSetupStepTarget {
        ThisComputer,
        Gateway,
        Device,
        Assistant,
        Memory,
        Project,
        Web,
    }
}

mirror! {
    /// What a person can do next on that computer.
    MobilePersonalUiaSetupStepAction of AssistantSetupStepAction {
        Nothing,
        Wait,
        Operator,
        Reconcile,
        Repair,
    }
}

mirror! {
    /// What one further check looks at.
    MobilePersonalUiaSetupHealthCheck of AssistantSetupHealthCheck {
        GatewayService,
        LocalListener,
        Update,
        AccessExpiry,
        OnionIdentity,
        Configuration,
        SetupSteps,
    }
}

mirror! {
    /// `Unknown` could not be checked and `Absent` does not exist there.
    MobilePersonalUiaSetupHealthState of AssistantSetupHealthState {
        Pass,
        Warn,
        Fail,
        Unknown,
        Absent,
    }
}

mirror! {
    /// Why a further check has its state.
    MobilePersonalUiaSetupHealthReason of AssistantSetupHealthReason {
        Running,
        Stopped,
        NotInstalled,
        ForeignService,
        Listening,
        NotListening,
        NotConfigured,
        UpToDate,
        UpdateAvailable,
        UpdateDismissed,
        NotChecked,
        Stale,
        OtherChannel,
        CheckFailed,
        NoExpiry,
        NotSoon,
        ExpiresSoon,
        Ready,
        Managed,
        Incomplete,
        Unchanged,
        Drifted,
        NoPlan,
        Settled,
        StepRunning,
        StepFailed,
        StepUncertain,
        Unreadable,
    }
}

mirror! {
    /// The range in which the earliest access ends.
    MobilePersonalUiaSetupExpiry of AssistantSetupExpiry {
        Days30,
        Days7,
        Day1,
    }
}

/// One step at its last local check. There is no apply handle.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaSetupStep {
    pub id: MobilePersonalUiaSetupStepId,
    pub required: bool,
    pub state: MobilePersonalUiaSetupStepState,
    pub reason: Option<MobilePersonalUiaSetupStepReason>,
    /// The time of the local receipt.
    pub observed_at: Option<String>,
    pub target: MobilePersonalUiaSetupStepTarget,
    pub action: MobilePersonalUiaSetupStepAction,
    /// Text for the operator of that computer. The app never runs it.
    pub command: Option<String>,
    /// Only a check without network and credentials can be repeated from here.
    pub recheckable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaSetupSteps {
    pub observed_at: String,
    pub state: MobilePersonalUiaSetupPlanState,
    pub topology: Option<MobilePersonalUiaSetupTopology>,
    /// None when nothing is planned or known, never zero.
    pub required_done: Option<u32>,
    pub required_total: Option<u32>,
    pub steps: Vec<MobilePersonalUiaSetupStep>,
    /// Leads to a usable plan where there is none. Also only text.
    #[uniffi(default = None)]
    pub command: Option<String>,
    /// How the operator lets the model see these results. Its presence means
    /// that the host answers a question that starts with /setup. Only text.
    #[uniffi(default = None)]
    pub question_approval: Option<String>,
}

/// Approves the setup results for the model, for one device. The operator
/// replaces the placeholder. The app never knows whether this was done.
#[cfg(feature = "onion")]
const QUESTION_APPROVAL: &str =
    "harw uia memory --device DEVICE setup-disclosure --allow-canonical-readership";

#[cfg(feature = "onion")]
fn mobile_proposal(
    proposal: &harw_protocol::uia::AssistantSetupProposal,
    definition_id: &str,
    config_revision: u64,
) -> MobilePersonalUiaSetupProposal {
    use MobilePersonalUiaSetupOperation as Operation;
    use harw_protocol::uia::{AssistantSetupProposal as Proposal, AssistantSetupStepId as Step};
    let (operation, command) = match proposal {
        Proposal::SelectUia { .. } => (None, Some("harw setup plan --step select-uia")),
        Proposal::SelectModel {
            provider,
            model,
            remote_processor,
            ..
        } => (
            Some(Operation::SelectModel {
                provider: provider.clone(),
                model: model.clone(),
                remote_processor: *remote_processor,
            }),
            Some("harw setup plan --step select-model"),
        ),
        Proposal::CheckProvider {
            provider,
            model,
            remote_processor,
            sends_credential,
            ..
        } => (
            Some(Operation::CheckProvider {
                provider: provider.clone(),
                model: model.clone(),
                remote_processor: *remote_processor,
                sends_credential: *sends_credential,
            }),
            Some("harw setup plan --step check-provider"),
        ),
        Proposal::CheckGateway { .. } => (
            Some(Operation::CheckGateway),
            Some("harw setup plan --step check-gateway"),
        ),
        Proposal::RepairStep { repair, .. } => {
            let command = match repair {
                Step::ProtectHome => Some("harw setup plan --step protect-home"),
                Step::GatewayService => Some("harw setup plan --step gateway-service"),
                Step::ToolsMcp => Some("harw setup plan --step tools-mcp"),
                Step::WebAccess => Some("harw setup plan --step web-access"),
                _ => None,
            };
            let operation = if command.is_some() {
                Operation::RepairStep {
                    step: (*repair).into(),
                }
            } else {
                Operation::Unsupported
            };
            (Some(operation), command)
        }
    };
    let (replaces_selection, personal_context_on_next_start) = match proposal {
        Proposal::SelectUia {
            replaces_selection,
            personal_context_on_next_start,
            ..
        } => (*replaces_selection, *personal_context_on_next_start),
        Proposal::SelectModel {
            replaces_selection, ..
        } => (*replaces_selection, false),
        Proposal::CheckProvider { .. }
        | Proposal::CheckGateway { .. }
        | Proposal::RepairStep { .. } => (false, false),
    };
    MobilePersonalUiaSetupProposal {
        definition_id: definition_id.to_owned(),
        config_revision,
        review_key: proposal.review_key(),
        replaces_selection,
        personal_context_on_next_start,
        operation,
        expires_at: Some(proposal.expires_at().to_string()),
        command: command.map(str::to_owned),
    }
}

#[cfg(feature = "onion")]
fn mobile_steps(value: &harw_protocol::uia::AssistantSetupSteps) -> MobilePersonalUiaSetupSteps {
    let counts = value
        .required_done()
        .and_then(|(done, total)| Some((u32::try_from(done).ok()?, u32::try_from(total).ok()?)));
    MobilePersonalUiaSetupSteps {
        observed_at: value.observed_at.to_string(),
        state: value.state.into(),
        topology: value.topology.map(Into::into),
        required_done: counts.map(|(done, _)| done),
        required_total: counts.map(|(_, total)| total),
        steps: value
            .steps
            .iter()
            .map(|step| MobilePersonalUiaSetupStep {
                id: step.id.into(),
                required: step.required,
                state: step.state.into(),
                reason: step.reason.map(Into::into),
                observed_at: step.observed_at.map(|at| at.to_string()),
                target: step.id.target().into(),
                action: value.action_for(step).into(),
                command: value.command_for(step).map(str::to_owned),
                recheckable: step.id.rechecks_locally(),
            })
            .collect(),
        command: value.plan_command().map(str::to_owned),
        question_approval: Some(QUESTION_APPROVAL.to_owned()),
    }
}

#[cfg(feature = "onion")]
fn mobile_health(value: harw_protocol::uia::AssistantSetupHealth) -> MobilePersonalUiaSetupHealth {
    use harw_protocol::uia::AssistantSetupHealthAction as Action;
    MobilePersonalUiaSetupHealth {
        observed_at: value.observed_at.to_string(),
        local_configuration_valid: value.local_configuration_valid,
        auth_file_private: value.auth_file_private,
        local_storage_ready: value.local_storage_ready,
        configured_model_available: value.configured_model_available,
        configured_uia_installed: value.configured_uia_installed,
        extended: value
            .extended
            .map(|extended| MobilePersonalUiaSetupExtendedHealth {
                rows: extended
                    .rows
                    .into_iter()
                    .map(|row| MobilePersonalUiaSetupHealthRow {
                        check: row.check.into(),
                        state: row.state.into(),
                        reason: row.reason.into(),
                        command: row.next_action().map(|action| {
                            match action {
                                Action::GatewayStatus => "harw gateway status",
                                Action::UpdateCheck => "harw update --check",
                                Action::DeviceList => "harw device list",
                                Action::SetupStatus => "harw setup status",
                                Action::SetupProgress => "harw setup progress",
                            }
                            .to_owned()
                        }),
                    })
                    .collect(),
                expires_within: extended.expires_within.map(Into::into),
                latest_version: extended.latest_version,
            }),
    }
}

#[cfg(feature = "onion")]
fn protocol_step(id: MobilePersonalUiaSetupStepId) -> harw_protocol::uia::AssistantSetupStepId {
    use MobilePersonalUiaSetupStepId as Id;
    use harw_protocol::uia::AssistantSetupStepId as Step;
    match id {
        Id::ProtectHome => Step::ProtectHome,
        Id::Bootstrap => Step::Bootstrap,
        Id::SelectModel => Step::SelectModel,
        Id::SelectUia => Step::SelectUia,
        Id::CheckProvider => Step::CheckProvider,
        Id::CheckGateway => Step::CheckGateway,
        Id::CheckDevice => Step::CheckDevice,
        Id::Handoff => Step::Handoff,
        Id::GatewayService => Step::GatewayService,
        Id::OnionIdentity => Step::OnionIdentity,
        Id::EnrollDevice => Step::EnrollDevice,
        Id::DeviceMembership => Step::DeviceMembership,
        Id::ProvisionAssistant => Step::ProvisionAssistant,
        Id::MemorySpace => Step::MemorySpace,
        Id::TrustProject => Step::TrustProject,
        Id::ToolsMcp => Step::ToolsMcp,
        Id::WebAccess => Step::WebAccess,
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    pub async fn setup(&self) -> MobilePersonalUiaSetup {
        self.read_setup(None).await
    }

    /// Asks for a new local check and returns the whole setup again. It is
    /// never repeated by itself and changes nothing on that computer.
    pub async fn recheck_setup(
        &self,
        step: MobilePersonalUiaSetupStepId,
    ) -> MobilePersonalUiaSetup {
        self.read_setup(Some(step)).await
    }
}

fn without_reply(status: Status) -> MobilePersonalUiaSetup {
    MobilePersonalUiaSetup {
        status,
        grant_revision: None,
        valid_for_millis: 0,
        checked_at: None,
        expires_at: None,
        handed_off_at: None,
        health: None,
        proposal: None,
        steps: None,
    }
}

impl MobilePersonalUiaVisit {
    #[cfg(not(feature = "onion"))]
    async fn read_setup(
        &self,
        _recheck: Option<MobilePersonalUiaSetupStepId>,
    ) -> MobilePersonalUiaSetup {
        without_reply(Status::Unsupported)
    }

    #[cfg(feature = "onion")]
    async fn read_setup(
        &self,
        recheck: Option<MobilePersonalUiaSetupStepId>,
    ) -> MobilePersonalUiaSetup {
        let recheck = recheck.map(protocol_step);
        // Every other check belongs to that computer. No connection is opened.
        if recheck.is_some_and(|step| !step.rechecks_locally()) {
            return without_reply(Status::Unsupported);
        }
        match self
            .exchange_setup(
                harw_protocol::uia::AssistantSetupRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                    // The single-use setup transport omits a field unless
                    // this exact connection acknowledged its extension.
                    include_proposal: true,
                    include_steps: true,
                    recheck,
                },
                false,
            )
            .await
        {
            Err(status) => without_reply(status),
            Ok(reply) => {
                let proposal = reply
                    .handoff
                    .as_ref()
                    .and_then(|item| item.proposal.as_ref())
                    .map(|proposal| {
                        mobile_proposal(proposal, &reply.definition.id, reply.config_revision.get())
                    });
                let steps = reply
                    .handoff
                    .as_ref()
                    .and_then(|item| item.steps.as_ref())
                    .map(mobile_steps);
                MobilePersonalUiaSetup {
                    status: Status::Ready,
                    proposal,
                    steps,
                    grant_revision: Some(reply.grant_revision.get()),
                    valid_for_millis: super::valid_interval(reply.checked_at, reply.expires_at),
                    checked_at: Some(reply.checked_at.to_string()),
                    expires_at: Some(reply.expires_at.to_string()),
                    handed_off_at: reply
                        .handoff
                        .as_ref()
                        .map(|item| item.handed_off_at.to_string()),
                    health: reply
                        .handoff
                        .and_then(|item| item.health)
                        .map(mobile_health),
                }
            }
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantSetupExpiry, AssistantSetupExtendedHealth, AssistantSetupHealth,
        AssistantSetupHealthCheck as Check, AssistantSetupHealthReason as HealthReason,
        AssistantSetupHealthRow, AssistantSetupHealthState as HealthState,
        AssistantSetupPlanState as PlanState, AssistantSetupProposal as Proposal,
        AssistantSetupStep, AssistantSetupStepId as Step, AssistantSetupStepReason as Reason,
        AssistantSetupStepState as State, AssistantSetupSteps, AssistantSetupTopology as Topology,
    };
    use harw_types::ContentDigest;

    fn plan(state: PlanState, steps: Vec<AssistantSetupStep>) -> AssistantSetupSteps {
        AssistantSetupSteps {
            observed_at: jiff::Timestamp::UNIX_EPOCH,
            state,
            topology: (!steps.is_empty()).then_some(Topology::PersonalAssistant),
            steps,
        }
    }

    #[test]
    fn steps_keep_unknown_apart_from_zero_and_derive_their_action() {
        for state in [PlanState::Unknown, PlanState::NotStarted] {
            let view = mobile_steps(&plan(state, Vec::new()));
            assert_eq!((view.required_done, view.required_total), (None, None));
            assert!(view.topology.is_none() && view.steps.is_empty());
            assert_eq!(view.question_approval.as_deref(), Some(QUESTION_APPROVAL));
        }
        let row = |id, state, reason| AssistantSetupStep {
            id,
            required: true,
            state,
            reason,
            observed_at: None,
        };
        let view = mobile_steps(&plan(
            PlanState::Active,
            vec![
                row(Step::ProtectHome, State::Verified, None),
                row(Step::SelectModel, State::Verified, Some(Reason::Drift)),
                row(Step::CheckProvider, State::Uncertain, None),
            ],
        ));
        assert_eq!(
            (view.required_done, view.required_total),
            (Some(1), Some(3))
        );
        assert_eq!(
            view.steps
                .iter()
                .map(|step| (step.action, step.recheckable, step.command.is_some()))
                .collect::<Vec<_>>(),
            [
                (MobilePersonalUiaSetupStepAction::Nothing, true, false),
                (MobilePersonalUiaSetupStepAction::Repair, true, true),
                (MobilePersonalUiaSetupStepAction::Reconcile, false, true),
            ]
        );
        assert!(view.command.is_none());
        assert_eq!(
            view.question_approval.as_deref(),
            Some("harw uia memory --device DEVICE setup-disclosure --allow-canonical-readership")
        );
        let stale = mobile_steps(&plan(
            PlanState::Stale,
            vec![row(Step::ProtectHome, State::Ready, None)],
        ));
        assert_eq!(stale.command.as_deref(), Some("harw setup cancel"));
        assert_eq!(stale.question_approval, view.question_approval);
        assert_eq!(
            stale.steps[0].action,
            MobilePersonalUiaSetupStepAction::Wait
        );
        assert!(stale.steps[0].command.is_none());
    }

    #[test]
    fn a_step_code_survives_both_directions() {
        for id in [Step::ProtectHome, Step::SelectUia, Step::WebAccess] {
            assert_eq!(protocol_step(id.into()), id);
        }
    }

    #[test]
    fn an_assistant_selection_keeps_its_values_and_names_no_operation() {
        let proposal = Proposal::SelectUia {
            reference: ContentDigest::of(b"reviewed"),
            expires_at: jiff::Timestamp::UNIX_EPOCH,
            replaces_selection: true,
            personal_context_on_next_start: true,
        };
        let view = mobile_proposal(&proposal, "fixture-uia", 12);
        assert_eq!(view.definition_id, "fixture-uia");
        assert_eq!(view.config_revision, 12);
        assert_eq!(view.review_key, proposal.review_key());
        assert!(view.replaces_selection && view.personal_context_on_next_start);
        assert!(view.operation.is_none());
    }

    #[test]
    fn a_new_kind_keeps_identifiers_and_key_out_of_its_command() {
        use MobilePersonalUiaSetupOperation as Operation;
        use MobilePersonalUiaSetupStepId as Id;
        let reference = ContentDigest::of(b"reviewed");
        let expires_at = jiff::Timestamp::UNIX_EPOCH;
        let (provider, model) = ("fixture-provider".to_owned(), "fixture/model".to_owned());
        let mut cases = vec![
            (
                Proposal::SelectModel {
                    reference,
                    expires_at,
                    provider: provider.clone(),
                    model: model.clone(),
                    replaces_selection: true,
                    remote_processor: false,
                },
                Operation::SelectModel {
                    provider: provider.clone(),
                    model: model.clone(),
                    remote_processor: false,
                },
                "harw setup plan --step select-model",
            ),
            (
                Proposal::CheckProvider {
                    reference,
                    expires_at,
                    provider: provider.clone(),
                    model: model.clone(),
                    remote_processor: true,
                    sends_credential: false,
                },
                Operation::CheckProvider {
                    provider,
                    model,
                    remote_processor: true,
                    sends_credential: false,
                },
                "harw setup plan --step check-provider",
            ),
            (
                Proposal::CheckGateway {
                    reference,
                    expires_at,
                },
                Operation::CheckGateway,
                "harw setup plan --step check-gateway",
            ),
        ];
        for (repair, step, command) in [
            (
                Step::ProtectHome,
                Id::ProtectHome,
                "harw setup plan --step protect-home",
            ),
            (
                Step::GatewayService,
                Id::GatewayService,
                "harw setup plan --step gateway-service",
            ),
            (
                Step::ToolsMcp,
                Id::ToolsMcp,
                "harw setup plan --step tools-mcp",
            ),
            (
                Step::WebAccess,
                Id::WebAccess,
                "harw setup plan --step web-access",
            ),
        ] {
            cases.push((
                Proposal::RepairStep {
                    reference,
                    expires_at,
                    repair,
                },
                Operation::RepairStep { step },
                command,
            ));
        }
        for (proposal, operation, command) in cases {
            let view = mobile_proposal(&proposal, "fixture-uia", 12);
            assert_eq!(
                view.replaces_selection,
                matches!(operation, Operation::SelectModel { .. })
            );
            assert!(!view.personal_context_on_next_start);
            assert_eq!(view.operation, Some(operation));
            assert_eq!(view.command.as_deref(), Some(command));
            assert_eq!(view.expires_at, Some(expires_at.to_string()));
            assert_eq!(view.review_key, proposal.review_key());
        }
    }

    #[test]
    fn a_repair_without_a_known_command_is_unsupported() {
        let view = mobile_proposal(
            &Proposal::RepairStep {
                reference: ContentDigest::of(b"reviewed"),
                expires_at: jiff::Timestamp::UNIX_EPOCH,
                repair: Step::TrustProject,
            },
            "fixture-uia",
            12,
        );
        assert_eq!(
            view.operation,
            Some(MobilePersonalUiaSetupOperation::Unsupported)
        );
        assert!(view.command.is_none());
    }

    fn health(extended: Option<AssistantSetupExtendedHealth>) -> AssistantSetupHealth {
        AssistantSetupHealth {
            observed_at: jiff::Timestamp::UNIX_EPOCH,
            local_configuration_valid: true,
            auth_file_private: true,
            local_storage_ready: true,
            configured_model_available: true,
            configured_uia_installed: true,
            extended,
        }
    }

    #[test]
    fn missing_further_checks_stay_missing() {
        assert!(mobile_health(health(None)).extended.is_none());
    }

    #[test]
    fn further_checks_keep_their_state_and_name_a_command_only_for_findings() {
        let row = |check, state, reason| AssistantSetupHealthRow {
            check,
            state,
            reason,
        };
        let view = mobile_health(health(Some(AssistantSetupExtendedHealth {
            rows: vec![
                row(
                    Check::GatewayService,
                    HealthState::Pass,
                    HealthReason::Running,
                ),
                row(
                    Check::Update,
                    HealthState::Warn,
                    HealthReason::UpdateAvailable,
                ),
                row(
                    Check::SetupSteps,
                    HealthState::Fail,
                    HealthReason::StepFailed,
                ),
                row(
                    Check::Configuration,
                    HealthState::Unknown,
                    HealthReason::Unreadable,
                ),
                row(
                    Check::OnionIdentity,
                    HealthState::Absent,
                    HealthReason::NotConfigured,
                ),
            ],
            expires_within: Some(AssistantSetupExpiry::Days7),
            latest_version: Some("9.9.9".into()),
        })));
        let Some(extended) = view.extended else {
            panic!("further checks were shared");
        };
        assert_eq!(
            extended
                .rows
                .iter()
                .map(|row| (row.state, row.command.as_deref()))
                .collect::<Vec<_>>(),
            [
                (MobilePersonalUiaSetupHealthState::Pass, None),
                (
                    MobilePersonalUiaSetupHealthState::Warn,
                    Some("harw update --check")
                ),
                (
                    MobilePersonalUiaSetupHealthState::Fail,
                    Some("harw setup progress")
                ),
                (MobilePersonalUiaSetupHealthState::Unknown, None),
                (MobilePersonalUiaSetupHealthState::Absent, None),
            ]
        );
        assert_eq!(
            extended.expires_within,
            Some(MobilePersonalUiaSetupExpiry::Days7)
        );
        assert_eq!(extended.latest_version.as_deref(), Some("9.9.9"));
    }
}
