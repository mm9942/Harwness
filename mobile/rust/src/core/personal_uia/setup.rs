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
}

#[derive(uniffi::Record)]
pub struct MobilePersonalUiaSetupHealth {
    pub observed_at: String,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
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
                let proposal =
                    reply
                        .handoff
                        .as_ref()
                        .and_then(|item| item.proposal)
                        .map(|proposal| {
                            let harw_protocol::uia::AssistantSetupProposal::SelectUia {
                                replaces_selection,
                                personal_context_on_next_start,
                                ..
                            } = proposal;
                            MobilePersonalUiaSetupProposal {
                                definition_id: reply.definition.id.clone(),
                                config_revision: reply.config_revision.get(),
                                review_key: proposal.review_key(),
                                replaces_selection,
                                personal_context_on_next_start,
                            }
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
                    health: reply.handoff.and_then(|item| item.health).map(|value| {
                        MobilePersonalUiaSetupHealth {
                            observed_at: value.observed_at.to_string(),
                            local_configuration_valid: value.local_configuration_valid,
                            auth_file_private: value.auth_file_private,
                            local_storage_ready: value.local_storage_ready,
                            configured_model_available: value.configured_model_available,
                            configured_uia_installed: value.configured_uia_installed,
                        }
                    }),
                }
            }
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantSetupPlanState as PlanState, AssistantSetupStep, AssistantSetupStepId as Step,
        AssistantSetupStepReason as Reason, AssistantSetupStepState as State, AssistantSetupSteps,
        AssistantSetupTopology as Topology,
    };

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
        assert_eq!((view.required_done, view.required_total), (Some(1), Some(3)));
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
        let stale = mobile_steps(&plan(
            PlanState::Stale,
            vec![row(Step::ProtectHome, State::Ready, None)],
        ));
        assert_eq!(stale.command.as_deref(), Some("harw setup cancel"));
        assert_eq!(stale.steps[0].action, MobilePersonalUiaSetupStepAction::Wait);
        assert!(stale.steps[0].command.is_none());
    }

    #[test]
    fn a_step_code_survives_both_directions() {
        for id in [Step::ProtectHome, Step::SelectUia, Step::WebAccess] {
            assert_eq!(protocol_step(id.into()), id);
        }
    }
}
