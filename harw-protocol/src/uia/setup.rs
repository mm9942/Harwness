//! Owner-approved setup evidence and an optional next step for one Personal UIA.
//! The wire vocabulary has no text fields for local paths, credentials,
//! receipt IDs, notebook contents or service URLs. The only identifiers of a
//! local choice are the configured provider and model of a pending proposal,
//! which a separate approval shares with exactly one enrollment.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{AssistantInstanceRef, DefinitionRef, UiaProtocolError};

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    /// Old readers only receive historical observations.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_proposal: bool,
    /// Sent only after the steps feature was acknowledged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_steps: bool,
    /// Ask for a fresh local observation because of this step. The answer is
    /// the whole reply. Nothing is executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck: Option<AssistantSetupStepId>,
}

/// An exact comparison with a new local plan. For a UIA the definition of the
/// selected instance is the only destination. There is no confirm or apply
/// verb. Every kind after the first is sent only with the steps feature.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantSetupProposal {
    SelectUia {
        reference: ContentDigest,
        expires_at: Timestamp,
        replaces_selection: bool,
        personal_context_on_next_start: bool,
    },
    /// Use an already configured model as the default of the local profile.
    SelectModel {
        reference: ContentDigest,
        expires_at: Timestamp,
        provider: String,
        model: String,
        replaces_selection: bool,
        remote_processor: bool,
    },
    /// Ask a configured provider once for its model list.
    CheckProvider {
        reference: ContentDigest,
        expires_at: Timestamp,
        provider: String,
        model: String,
        remote_processor: bool,
        sends_credential: bool,
    },
    CheckGateway {
        reference: ContentDigest,
        expires_at: Timestamp,
    },
    /// Do one step again which needs no identifier. The tag is named `step`,
    /// so this field is not.
    RepairStep {
        reference: ContentDigest,
        expires_at: Timestamp,
        repair: AssistantSetupStepId,
    },
}

impl AssistantSetupProposal {
    fn comparison(&self) -> (&ContentDigest, Timestamp) {
        match self {
            Self::SelectUia {
                reference,
                expires_at,
                ..
            }
            | Self::SelectModel {
                reference,
                expires_at,
                ..
            }
            | Self::CheckProvider {
                reference,
                expires_at,
                ..
            }
            | Self::CheckGateway {
                reference,
                expires_at,
            }
            | Self::RepairStep {
                reference,
                expires_at,
                ..
            } => (reference, *expires_at),
        }
    }

    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        self.comparison().1
    }

    /// Non-authorizing input for the operator's independent setup plan.
    #[must_use]
    pub fn review_key(&self) -> String {
        let (reference, expires_at) = self.comparison();
        format!("{}.{reference}", expires_at.as_second())
    }

    /// Whether only a peer with the steps feature knows this kind. An older
    /// one would refuse the whole reply.
    #[must_use]
    pub fn needs_steps(&self) -> bool {
        !matches!(self, Self::SelectUia { .. })
    }

    fn valid(&self) -> bool {
        match self {
            Self::SelectUia { .. } | Self::CheckGateway { .. } => true,
            Self::SelectModel {
                provider, model, ..
            }
            | Self::CheckProvider {
                provider, model, ..
            } => identifier(provider) && identifier(model),
            Self::RepairStep { repair, .. } => repair.proposable_repair(),
        }
    }
}

/// The identifiers which the local operator commands accept as well. Neither
/// a path nor a URL.
fn identifier(id: &str) -> bool {
    (1..=200).contains(&id.len())
        && !id.contains("..")
        && !id.contains("//")
        && !id.starts_with(['/', '.'])
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/@+".contains(&byte))
}

impl AssistantSetupRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.instance.validate()?;
        self.definition.validate()?;
        if self
            .recheck
            .is_some_and(|step| !self.include_steps || !step.rechecks_locally())
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(())
    }
}

/// The most rows one reply may carry.
pub const MAX_ASSISTANT_SETUP_STEPS: usize = 24;

/// The fixed steps of a local setup plan.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupStepId {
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

/// What a step concerns. Derived from its ID and never sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantSetupStepTarget {
    ThisComputer,
    Gateway,
    Device,
    Assistant,
    Memory,
    Project,
    Web,
}

impl AssistantSetupStepTarget {
    /// The stable code for the views of a client.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ThisComputer => "this_computer",
            Self::Gateway => "gateway",
            Self::Device => "device",
            Self::Assistant => "assistant",
            Self::Memory => "memory",
            Self::Project => "project",
            Self::Web => "web",
        }
    }
}

impl AssistantSetupStepId {
    #[must_use]
    pub fn target(self) -> AssistantSetupStepTarget {
        use AssistantSetupStepTarget as Target;
        match self {
            Self::ProtectHome
            | Self::Bootstrap
            | Self::SelectModel
            | Self::SelectUia
            | Self::CheckProvider
            | Self::ToolsMcp => Target::ThisComputer,
            Self::CheckGateway | Self::GatewayService | Self::OnionIdentity => Target::Gateway,
            Self::CheckDevice | Self::EnrollDevice | Self::DeviceMembership | Self::Handoff => {
                Target::Device
            }
            Self::ProvisionAssistant => Target::Assistant,
            Self::MemorySpace => Target::Memory,
            Self::TrustProject => Target::Project,
            Self::WebAccess => Target::Web,
        }
    }

    /// Whether a local read alone can answer again. The other steps need the
    /// network or a credential and stay with the operator.
    #[must_use]
    pub fn rechecks_locally(self) -> bool {
        match self {
            Self::CheckProvider
            | Self::CheckGateway
            | Self::CheckDevice
            | Self::Handoff
            | Self::MemorySpace
            | Self::WebAccess => false,
            Self::ProtectHome
            | Self::Bootstrap
            | Self::SelectModel
            | Self::SelectUia
            | Self::GatewayService
            | Self::OnionIdentity
            | Self::EnrollDevice
            | Self::DeviceMembership
            | Self::ProvisionAssistant
            | Self::TrustProject
            | Self::ToolsMcp => true,
        }
    }

    /// Whether an assistant may propose this step as a repair. These need no
    /// identifier and grant no device, membership, trust, memory or credential.
    #[must_use]
    pub fn proposable_repair(self) -> bool {
        match self {
            Self::ProtectHome | Self::GatewayService | Self::ToolsMcp | Self::WebAccess => true,
            Self::Bootstrap
            | Self::SelectModel
            | Self::SelectUia
            | Self::CheckProvider
            | Self::CheckGateway
            | Self::CheckDevice
            | Self::Handoff
            | Self::OnionIdentity
            | Self::EnrollDevice
            | Self::DeviceMembership
            | Self::ProvisionAssistant
            | Self::MemorySpace
            | Self::TrustProject => false,
        }
    }

    /// The preview of this step. Placeholders only, the operator supplies the
    /// identifiers.
    fn plan_command(self) -> &'static str {
        match self {
            Self::ProtectHome => "harw setup plan --in-plan --step protect-home",
            Self::Bootstrap => "harw setup plan --in-plan --step bootstrap",
            Self::SelectModel => {
                "harw setup plan --in-plan --step select-model --provider PROVIDER --model-id MODEL"
            }
            Self::SelectUia => {
                "harw setup plan --in-plan --step select-uia --definition DEFINITION"
            }
            Self::CheckProvider => {
                "harw setup plan --in-plan --step check-provider --provider PROVIDER --model-id MODEL"
            }
            Self::CheckGateway => "harw setup plan --in-plan --step check-gateway",
            Self::CheckDevice => {
                "harw setup plan --in-plan --step check-device --instance INSTANCE --device DEVICE"
            }
            Self::Handoff => {
                "harw setup plan --in-plan --step handoff --instance INSTANCE --device DEVICE --source-receipt BOOTSTRAP"
            }
            Self::GatewayService => "harw setup plan --in-plan --step gateway-service",
            Self::OnionIdentity => "harw setup plan --in-plan --step onion-identity",
            Self::EnrollDevice => "harw setup plan --in-plan --step enroll-device --device DEVICE",
            Self::DeviceMembership => {
                "harw setup plan --in-plan --step device-membership --device DEVICE"
            }
            Self::ProvisionAssistant => {
                "harw setup plan --in-plan --step provision-assistant --definition DEFINITION --device DEVICE"
            }
            Self::MemorySpace => {
                "harw setup plan --in-plan --step memory-space --instance INSTANCE --device DEVICE --space SPACE"
            }
            Self::TrustProject => {
                "harw setup plan --in-plan --step trust-project --project PROJECT"
            }
            Self::ToolsMcp => "harw setup plan --in-plan --step tools-mcp",
            Self::WebAccess => "harw setup plan --in-plan --step web-access",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupTopology {
    ThisComputer,
    ThisComputerWithGateway,
    PersonalAssistant,
    PersonalAssistantWithDevices,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupPlanState {
    NotStarted,
    Active,
    Complete,
    Cancelled,
    Stale,
    /// The host could not read its plan now. Distinct from `NotStarted`.
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupStepState {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupStepReason {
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

/// What a person has to do. Derived, so that it cannot contradict the state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantSetupStepAction {
    Nothing,
    /// Another step or a new plan comes first.
    Wait,
    /// Plan and confirm the step on that computer.
    Operator,
    /// Settle an unknown outcome before any new attempt.
    Reconcile,
    Repair,
}

impl AssistantSetupStepAction {
    /// The stable code for the views of a client.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nothing => "nothing",
            Self::Wait => "wait",
            Self::Operator => "operator",
            Self::Reconcile => "reconcile",
            Self::Repair => "repair",
        }
    }
}

/// One redacted row. It has no name, path, address or receipt reference.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupStep {
    pub id: AssistantSetupStepId,
    pub required: bool,
    pub state: AssistantSetupStepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AssistantSetupStepReason>,
    /// The time of the local receipt, never the time of this read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<Timestamp>,
}

impl AssistantSetupStep {
    /// Verified and still matching. Nothing else counts as done.
    #[must_use]
    pub fn done(&self) -> bool {
        self.state == AssistantSetupStepState::Verified
            && self.reason != Some(AssistantSetupStepReason::Drift)
    }

    /// Holds while the plan is open. See `AssistantSetupSteps::action_for`.
    fn action(&self) -> AssistantSetupStepAction {
        use AssistantSetupStepAction as Action;
        use AssistantSetupStepState as State;
        match self.state {
            // An admitted effect is settled first, whatever else changed.
            State::Running | State::Verifying | State::Uncertain => Action::Reconcile,
            _ if self.reason == Some(AssistantSetupStepReason::Drift) => Action::Repair,
            State::Verified | State::Skipped | State::Unsupported => Action::Nothing,
            State::Draft | State::Preflight => Action::Wait,
            State::Blocked | State::Failed => Action::Repair,
            State::AwaitingInput | State::AwaitingApproval | State::Ready => Action::Operator,
        }
    }

    fn operator_command(&self, action: AssistantSetupStepAction) -> Option<&'static str> {
        match action {
            AssistantSetupStepAction::Nothing | AssistantSetupStepAction::Wait => None,
            AssistantSetupStepAction::Reconcile => Some("harw setup next"),
            AssistantSetupStepAction::Repair if self.state == AssistantSetupStepState::Blocked => {
                Some("harw setup progress")
            }
            AssistantSetupStepAction::Operator | AssistantSetupStepAction::Repair => {
                Some(self.id.plan_command())
            }
        }
    }
}

/// The setup plan of that computer at one local observation. Absent on an
/// older host and where this enrollment does not share it.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupSteps {
    pub observed_at: Timestamp,
    pub state: AssistantSetupPlanState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology: Option<AssistantSetupTopology>,
    pub steps: Vec<AssistantSetupStep>,
}

impl AssistantSetupSteps {
    /// Done and total of the required steps. None where nothing is known or
    /// planned, which is not the same as zero.
    #[must_use]
    pub fn required_done(&self) -> Option<(usize, usize)> {
        match self.state {
            AssistantSetupPlanState::NotStarted | AssistantSetupPlanState::Unknown => None,
            AssistantSetupPlanState::Active
            | AssistantSetupPlanState::Complete
            | AssistantSetupPlanState::Cancelled
            | AssistantSetupPlanState::Stale => {
                let required = self.steps.iter().filter(|step| step.required);
                Some((
                    required.clone().filter(|step| step.done()).count(),
                    required.count(),
                ))
            }
        }
    }

    /// What a person has to do for one row of this plan. The host refuses new
    /// work in an ended or outdated plan, so there only an open result is left.
    #[must_use]
    pub fn action_for(&self, step: &AssistantSetupStep) -> AssistantSetupStepAction {
        use AssistantSetupStepAction as Action;
        let action = step.action();
        match (self.state, action) {
            (AssistantSetupPlanState::Active | AssistantSetupPlanState::Complete, _)
            | (_, Action::Nothing | Action::Reconcile) => action,
            (_, Action::Wait | Action::Operator | Action::Repair) => Action::Wait,
        }
    }

    /// A command for the operator of that computer. No client runs it.
    #[must_use]
    pub fn command_for(&self, step: &AssistantSetupStep) -> Option<&'static str> {
        step.operator_command(self.action_for(step))
    }

    /// The command which leads to a usable plan where there is none.
    #[must_use]
    pub fn plan_command(&self) -> Option<&'static str> {
        match self.state {
            AssistantSetupPlanState::NotStarted | AssistantSetupPlanState::Cancelled => {
                Some("harw setup start --topology TOPOLOGY")
            }
            AssistantSetupPlanState::Stale => Some("harw setup cancel"),
            AssistantSetupPlanState::Active
            | AssistantSetupPlanState::Complete
            | AssistantSetupPlanState::Unknown => None,
        }
    }

    fn valid(&self, checked_at: Timestamp) -> bool {
        let mut seen = HashSet::new();
        let planned = !matches!(
            self.state,
            AssistantSetupPlanState::NotStarted | AssistantSetupPlanState::Unknown
        );
        self.topology.is_some() == planned
            && self.steps.is_empty() != planned
            && self.steps.len() <= MAX_ASSISTANT_SETUP_STEPS
            && self.observed_at <= checked_at
            && self.steps.iter().all(|step| {
                seen.insert(step.id) && step.observed_at.is_none_or(|at| at <= self.observed_at)
            })
    }
}

/// The most rows of further checks one observation may carry.
pub const MAX_ASSISTANT_SETUP_HEALTH_ROWS: usize = 7;

/// The further checks of a schedule which the owner approved for them.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupHealthCheck {
    GatewayService,
    LocalListener,
    Update,
    AccessExpiry,
    OnionIdentity,
    Configuration,
    SetupSteps,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupHealthState {
    Pass,
    Warn,
    Fail,
    /// Could not be checked. Never shown as a pass.
    Unknown,
    /// Does not exist on that computer, which is no finding.
    Absent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupHealthReason {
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

/// The earliest end of an access as a range. The time itself is never sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantSetupExpiry {
    Days30,
    Days7,
    Day1,
}

/// The one read-only next step of a finding for the operator of that
/// computer. Derived and never sent. No client runs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssistantSetupHealthAction {
    GatewayStatus,
    UpdateCheck,
    DeviceList,
    SetupStatus,
    SetupProgress,
}

/// One redacted row. It has no name, path, address or time.
#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupHealthRow {
    pub check: AssistantSetupHealthCheck,
    pub state: AssistantSetupHealthState,
    pub reason: AssistantSetupHealthReason,
}

impl AssistantSetupHealthRow {
    /// None where nothing was found.
    #[must_use]
    pub fn next_action(self) -> Option<AssistantSetupHealthAction> {
        use AssistantSetupHealthAction as Action;
        use AssistantSetupHealthCheck as Check;
        match self.state {
            AssistantSetupHealthState::Pass
            | AssistantSetupHealthState::Unknown
            | AssistantSetupHealthState::Absent => None,
            AssistantSetupHealthState::Warn | AssistantSetupHealthState::Fail => {
                Some(match self.check {
                    Check::GatewayService | Check::LocalListener => Action::GatewayStatus,
                    Check::Update => Action::UpdateCheck,
                    Check::AccessExpiry => Action::DeviceList,
                    Check::Configuration => Action::SetupStatus,
                    Check::OnionIdentity | Check::SetupSteps => Action::SetupProgress,
                })
            }
        }
    }
}

/// The further checks of one observation, sent only after the steps feature
/// was acknowledged.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupExtendedHealth {
    pub rows: Vec<AssistantSetupHealthRow>,
    /// Set exactly while an access ends soon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_within: Option<AssistantSetupExpiry>,
    /// Set exactly while a newer version is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
}

impl AssistantSetupExtendedHealth {
    fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        let warns = |check, reason: Option<AssistantSetupHealthReason>| {
            self.rows.iter().any(|row| {
                row.check == check
                    && row.state == AssistantSetupHealthState::Warn
                    && reason.is_none_or(|reason| row.reason == reason)
            })
        };
        (1..=MAX_ASSISTANT_SETUP_HEALTH_ROWS).contains(&self.rows.len())
            && self.rows.iter().all(|row| seen.insert(row.check))
            && self.expires_within.is_some() == warns(AssistantSetupHealthCheck::AccessExpiry, None)
            && self.latest_version.is_some()
                == warns(
                    AssistantSetupHealthCheck::Update,
                    Some(AssistantSetupHealthReason::UpdateAvailable),
                )
            && self.latest_version.as_deref().is_none_or(|version| {
                (1..=64).contains(&version.len())
                    && version
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
            })
    }
}

/// A completed local observation. None of the flags implies a live network
/// connection, access to credentials, or authority to make changes.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupHealth {
    pub observed_at: Timestamp,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
    /// Only for a schedule with the further checks and a peer with the steps
    /// feature. Absent means not checked or not sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended: Option<AssistantSetupExtendedHealth>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupHandoff {
    pub handed_off_at: Timestamp,
    pub health: Option<AssistantSetupHealth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<AssistantSetupProposal>,
    /// Needs its own approval for this enrollment. Absent means not shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<AssistantSetupSteps>,
}

/// Only the latest intact setup handoff. Each optional observation or
/// proposal needs approval under this device's exact notebook enrollment.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSetupReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub handoff: Option<AssistantSetupHandoff>,
}

impl AssistantSetupReply {
    pub fn validate_for(&self, request: &AssistantSetupRequest) -> Result<(), UiaProtocolError> {
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.expires_at <= self.checked_at
            || self.handoff.as_ref().is_some_and(|handoff| {
                handoff.handed_off_at > self.checked_at
                    || handoff.proposal.as_ref().is_some_and(|proposal| {
                        let expiry = proposal.expires_at();
                        !request.include_proposal
                            || !proposal.valid()
                            || (proposal.needs_steps() && !request.include_steps)
                            || expiry.subsec_nanosecond() != 0
                            || expiry.as_second() <= 0
                            || expiry.as_second() > self.checked_at.as_second().saturating_add(600)
                            || self.expires_at > expiry
                    })
                    || handoff.health.as_ref().is_some_and(|health| {
                        health.observed_at < handoff.handed_off_at
                            || health.observed_at > self.checked_at
                            || health
                                .extended
                                .as_ref()
                                .is_some_and(|extended| !request.include_steps || !extended.valid())
                    })
                    || handoff.steps.as_ref().is_some_and(|steps| {
                        !request.include_steps || !steps.valid(self.checked_at)
                    })
            })
        {
            return Err(UiaProtocolError::Capabilities);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const STEPS: [AssistantSetupStepId; 17] = {
        use AssistantSetupStepId::*;
        [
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
        ]
    };

    fn request() -> Value {
        json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5,
        })
    }

    fn step(id: AssistantSetupStepId, state: AssistantSetupStepState) -> AssistantSetupStep {
        AssistantSetupStep {
            id,
            required: true,
            state,
            reason: None,
            observed_at: None,
        }
    }

    fn plan(steps: Vec<AssistantSetupStep>) -> AssistantSetupSteps {
        AssistantSetupSteps {
            observed_at: Timestamp::UNIX_EPOCH,
            state: AssistantSetupPlanState::Active,
            topology: Some(AssistantSetupTopology::PersonalAssistantWithDevices),
            steps,
        }
    }

    #[test]
    fn older_messages_parse_and_keep_their_exact_form() -> TestResult {
        let raw = request();
        let parsed: AssistantSetupRequest = serde_json::from_value(raw.clone())?;
        assert!(!parsed.include_steps && parsed.recheck.is_none());
        assert_eq!(serde_json::to_value(&parsed)?, raw);
        let raw = json!({"handed_off_at":"2026-01-01T00:00:00Z", "health":null});
        let parsed: AssistantSetupHandoff = serde_json::from_value(raw.clone())?;
        assert!(parsed.steps.is_none());
        assert_eq!(serde_json::to_value(&parsed)?, raw);
        Ok(())
    }

    #[test]
    fn a_recheck_needs_the_steps_and_a_purely_local_check() -> TestResult {
        let local = STEPS.into_iter().filter(|step| step.rechecks_locally());
        assert_eq!(local.count(), 11);
        for step in STEPS {
            let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
            request.recheck = Some(step);
            assert!(request.validate().is_err());
            request.include_steps = true;
            assert_eq!(request.validate().is_ok(), step.rechecks_locally());
        }
        Ok(())
    }

    #[test]
    fn steps_are_bounded_requested_and_never_from_the_future() -> TestResult {
        let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
        let reply = |steps| AssistantSetupReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: NonZeroU64::MIN,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::MAX,
            handoff: Some(AssistantSetupHandoff {
                handed_off_at: Timestamp::UNIX_EPOCH,
                health: None,
                proposal: None,
                steps,
            }),
        };
        let row = || {
            step(
                AssistantSetupStepId::Bootstrap,
                AssistantSetupStepState::Ready,
            )
        };
        let later = Timestamp::from_second(1)?;
        let empty = |state| AssistantSetupSteps {
            state,
            topology: None,
            ..plan(Vec::new())
        };
        let absent = reply(None);
        let valid = [
            reply(Some(plan(vec![row()]))),
            reply(Some(empty(AssistantSetupPlanState::NotStarted))),
            reply(Some(empty(AssistantSetupPlanState::Unknown))),
        ];
        let invalid = [
            reply(Some(plan(vec![row(), row()]))),
            reply(Some(plan(Vec::new()))),
            reply(Some(empty(AssistantSetupPlanState::Active))),
            reply(Some(AssistantSetupSteps {
                state: AssistantSetupPlanState::Unknown,
                ..plan(vec![row()])
            })),
            reply(Some(AssistantSetupSteps {
                observed_at: later,
                ..plan(vec![row()])
            })),
            reply(Some(plan(vec![AssistantSetupStep {
                observed_at: Some(later),
                ..row()
            }]))),
        ];
        absent.validate_for(&request)?;
        assert!(
            valid
                .iter()
                .all(|reply| reply.validate_for(&request).is_err())
        );
        request.include_steps = true;
        absent.validate_for(&request)?;
        for reply in &valid {
            reply.validate_for(&request)?;
        }
        assert!(
            invalid
                .iter()
                .all(|reply| reply.validate_for(&request).is_err())
        );
        let mut named = serde_json::to_value(plan(vec![row()]))?;
        named["steps"][0]["name"] = json!("phone");
        assert!(serde_json::from_value::<AssistantSetupSteps>(named).is_err());
        Ok(())
    }

    #[test]
    fn the_largest_list_stays_below_the_setup_message_limit() -> TestResult {
        let rows = (0..MAX_ASSISTANT_SETUP_STEPS)
            .map(|_| AssistantSetupStep {
                required: false,
                reason: Some(AssistantSetupStepReason::DependencyUnsupported),
                observed_at: Some(Timestamp::MAX),
                ..step(
                    AssistantSetupStepId::ProvisionAssistant,
                    AssistantSetupStepState::AwaitingApproval,
                )
            })
            .collect();
        let bytes = serde_json::to_vec(&plan(rows))?;
        assert!(bytes.len() < crate::channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES);
        Ok(())
    }

    // Every kind in its exact wire form, the older one first.
    fn proposals() -> Vec<Value> {
        let reference = ContentDigest::of(b"comparison only");
        let expires_at = "1970-01-01T00:05:00Z";
        vec![
            json!({"step":"select_uia", "reference":reference, "expires_at":expires_at,
                "replaces_selection":true, "personal_context_on_next_start":false}),
            json!({"step":"select_model", "reference":reference, "expires_at":expires_at,
                "provider":"fixture", "model":"vendor/model-1:free",
                "replaces_selection":true, "remote_processor":true}),
            json!({"step":"check_provider", "reference":reference, "expires_at":expires_at,
                "provider":"fixture", "model":"model-1",
                "remote_processor":false, "sends_credential":true}),
            json!({"step":"check_gateway", "reference":reference, "expires_at":expires_at}),
            json!({"step":"repair_step", "reference":reference, "expires_at":expires_at,
                "repair":"protect_home"}),
        ]
    }

    fn offering(
        request: &AssistantSetupRequest,
        proposal: Value,
        steps: Option<AssistantSetupSteps>,
    ) -> Result<AssistantSetupReply, Box<dyn std::error::Error>> {
        Ok(AssistantSetupReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: NonZeroU64::MIN,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: Timestamp::from_second(300)?,
            handoff: Some(AssistantSetupHandoff {
                handed_off_at: Timestamp::UNIX_EPOCH,
                health: None,
                proposal: Some(serde_json::from_value(proposal)?),
                steps,
            }),
        })
    }

    #[test]
    fn every_proposal_has_one_exact_form_and_no_way_to_apply_it() -> TestResult {
        for raw in proposals() {
            let parsed: AssistantSetupProposal = serde_json::from_value(raw.clone())?;
            assert_eq!(serde_json::to_value(&parsed)?, raw);
            assert_eq!(parsed.expires_at(), Timestamp::from_second(300)?);
            assert_eq!(
                parsed.review_key(),
                format!("300.{}", ContentDigest::of(b"comparison only"))
            );
            assert_eq!(parsed.needs_steps(), raw["step"] != "select_uia");
            for field in ["confirm", "approve_effect", "url", "command", "definition"] {
                let mut extra = raw.clone();
                extra[field] = json!("forbidden");
                assert!(serde_json::from_value::<AssistantSetupProposal>(extra).is_err());
            }
        }
        let unknown = json!({"step":"apply", "reference":ContentDigest::of(b"x"),
            "expires_at":"1970-01-01T00:05:00Z"});
        assert!(serde_json::from_value::<AssistantSetupProposal>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn a_new_kind_of_proposal_needs_the_steps_feature_too() -> TestResult {
        let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
        for raw in proposals() {
            let older = raw["step"] == "select_uia";
            let reply = offering(&request, raw, None)?;
            for (include_proposal, include_steps, accepted) in [
                (false, false, false),
                (false, true, false),
                (true, false, older),
                (true, true, true),
            ] {
                request.include_proposal = include_proposal;
                request.include_steps = include_steps;
                assert_eq!(reply.validate_for(&request).is_ok(), accepted);
            }
        }
        Ok(())
    }

    #[test]
    fn a_proposal_names_neither_a_path_nor_a_step_outside_the_allowlist() -> TestResult {
        let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
        request.include_proposal = true;
        request.include_steps = true;
        let long = "a".repeat(201);
        for raw in &proposals()[1..3] {
            for field in ["provider", "model"] {
                for bad in ["", long.as_str(), "../x", "a//b", "a b", "/etc", ".hidden"] {
                    let mut named = raw.clone();
                    named[field] = json!(bad);
                    assert!(
                        offering(&request, named, None)?
                            .validate_for(&request)
                            .is_err()
                    );
                }
            }
        }
        for step in STEPS {
            let mut raw = proposals().remove(4);
            raw["repair"] = json!(step);
            let accepted = offering(&request, raw, None)?
                .validate_for(&request)
                .is_ok();
            assert_eq!(accepted, step.proposable_repair());
        }
        let repairs = STEPS.into_iter().filter(|step| step.proposable_repair());
        assert_eq!(repairs.count(), 4);
        Ok(())
    }

    #[test]
    fn the_largest_list_and_proposal_fit_into_one_setup_message() -> TestResult {
        let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
        request.include_proposal = true;
        request.include_steps = true;
        let mut proposal = proposals().remove(1);
        for field in ["provider", "model"] {
            proposal[field] = json!("a".repeat(200));
        }
        let rows = (0..MAX_ASSISTANT_SETUP_STEPS)
            .map(|_| AssistantSetupStep {
                required: false,
                reason: Some(AssistantSetupStepReason::DependencyUnsupported),
                observed_at: Some(Timestamp::MAX),
                ..step(
                    AssistantSetupStepId::ProvisionAssistant,
                    AssistantSetupStepState::AwaitingApproval,
                )
            })
            .collect();
        let mut reply = offering(&request, proposal, Some(plan(rows)))?;
        if let Some(handoff) = &mut reply.handoff {
            handoff.health = Some(health(Some(extended())));
        }
        let bytes = serde_json::to_vec(&reply)?;
        assert!(bytes.len() < crate::channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES);
        Ok(())
    }

    const CHECKS: [AssistantSetupHealthCheck; 7] = {
        use AssistantSetupHealthCheck::*;
        [
            GatewayService,
            LocalListener,
            Update,
            AccessExpiry,
            OnionIdentity,
            Configuration,
            SetupSteps,
        ]
    };

    /// Every check with its longest reason and both optional values.
    fn extended() -> AssistantSetupExtendedHealth {
        use AssistantSetupHealthReason as Reason;
        use AssistantSetupHealthState as State;
        AssistantSetupExtendedHealth {
            rows: CHECKS
                .into_iter()
                .map(|check| {
                    let (state, reason) = match check {
                        AssistantSetupHealthCheck::Update => (State::Warn, Reason::UpdateAvailable),
                        AssistantSetupHealthCheck::AccessExpiry => {
                            (State::Warn, Reason::ExpiresSoon)
                        }
                        _ => (State::Unknown, Reason::UpdateDismissed),
                    };
                    AssistantSetupHealthRow {
                        check,
                        state,
                        reason,
                    }
                })
                .collect(),
            expires_within: Some(AssistantSetupExpiry::Days30),
            latest_version: Some("1".repeat(64)),
        }
    }

    fn health(extended: Option<AssistantSetupExtendedHealth>) -> AssistantSetupHealth {
        AssistantSetupHealth {
            observed_at: Timestamp::UNIX_EPOCH,
            local_configuration_valid: false,
            auth_file_private: false,
            local_storage_ready: false,
            configured_model_available: false,
            configured_uia_installed: false,
            extended,
        }
    }

    #[test]
    fn older_health_keeps_its_form_and_further_checks_have_one_exact_form() -> TestResult {
        let raw = json!({
            "observed_at":"1970-01-01T00:00:00Z", "local_configuration_valid":false,
            "auth_file_private":false, "local_storage_ready":false,
            "configured_model_available":false, "configured_uia_installed":false,
        });
        let parsed: AssistantSetupHealth = serde_json::from_value(raw.clone())?;
        assert!(parsed == health(None));
        assert_eq!(serde_json::to_value(&parsed)?, raw);

        let raw = json!({
            "rows":[
                {"check":"gateway_service", "state":"fail", "reason":"stopped"},
                {"check":"update", "state":"warn", "reason":"update_available"},
                {"check":"access_expiry", "state":"warn", "reason":"expires_soon"},
            ],
            "expires_within":"days7", "latest_version":"1.2.3",
        });
        let parsed: AssistantSetupExtendedHealth = serde_json::from_value(raw.clone())?;
        assert!(parsed.valid());
        assert_eq!(serde_json::to_value(&parsed)?, raw);
        for field in ["path", "device", "expires_at", "address"] {
            let mut named = raw.clone();
            named[field] = json!("private");
            assert!(serde_json::from_value::<AssistantSetupExtendedHealth>(named).is_err());
            let mut named = raw.clone();
            named["rows"][0][field] = json!("private");
            assert!(serde_json::from_value::<AssistantSetupExtendedHealth>(named).is_err());
        }
        Ok(())
    }

    #[test]
    fn further_checks_need_the_steps_feature_and_stay_consistent() -> TestResult {
        let mut request: AssistantSetupRequest = serde_json::from_value(request())?;
        request.include_proposal = true;
        let base = offering(&request, proposals().remove(0), None)?;
        let reply = |extended| {
            let mut reply = base.clone();
            if let Some(handoff) = &mut reply.handoff {
                handoff.health = Some(health(Some(extended)));
            }
            reply
        };
        assert!(reply(extended()).validate_for(&request).is_err());
        request.include_steps = true;
        reply(extended()).validate_for(&request)?;

        let edits: [fn(&mut AssistantSetupExtendedHealth); 9] = [
            |value| value.rows.clear(),
            |value| value.rows[0].check = AssistantSetupHealthCheck::SetupSteps,
            |value| value.rows.push(value.rows[0]),
            |value| value.expires_within = None,
            |value| value.latest_version = None,
            |value| value.latest_version = Some(String::new()),
            |value| value.latest_version = Some("1.2 /etc".into()),
            |value| value.latest_version = Some("1".repeat(65)),
            |value| value.rows[2].reason = AssistantSetupHealthReason::NotChecked,
        ];
        for (index, edit) in edits.into_iter().enumerate() {
            let mut value = extended();
            edit(&mut value);
            assert!(reply(value).validate_for(&request).is_err(), "{index}");
        }
        Ok(())
    }

    #[test]
    fn only_a_finding_has_a_next_step() {
        use AssistantSetupHealthAction as Action;
        use AssistantSetupHealthState as State;
        let actions = [
            Action::GatewayStatus,
            Action::GatewayStatus,
            Action::UpdateCheck,
            Action::DeviceList,
            Action::SetupProgress,
            Action::SetupStatus,
            Action::SetupProgress,
        ];
        for (check, action) in CHECKS.into_iter().zip(actions) {
            for (state, expected) in [
                (State::Pass, None),
                (State::Unknown, None),
                (State::Absent, None),
                (State::Warn, Some(action)),
                (State::Fail, Some(action)),
            ] {
                let row = AssistantSetupHealthRow {
                    check,
                    state,
                    reason: AssistantSetupHealthReason::Unreadable,
                };
                assert_eq!(row.next_action(), expected);
            }
        }
    }

    #[test]
    fn only_a_current_verification_is_done_and_unknown_is_not_zero() {
        use AssistantSetupStepId::{Bootstrap, CheckGateway, ProtectHome, SelectModel};
        let mut steps = plan(vec![
            step(ProtectHome, AssistantSetupStepState::Verified),
            AssistantSetupStep {
                reason: Some(AssistantSetupStepReason::Drift),
                ..step(Bootstrap, AssistantSetupStepState::Verified)
            },
            step(CheckGateway, AssistantSetupStepState::Uncertain),
            AssistantSetupStep {
                required: false,
                ..step(SelectModel, AssistantSetupStepState::Verified)
            },
        ]);
        assert_eq!(steps.required_done(), Some((1, 3)));
        for state in [
            AssistantSetupPlanState::NotStarted,
            AssistantSetupPlanState::Unknown,
        ] {
            steps.state = state;
            assert_eq!(steps.required_done(), None);
        }
    }

    #[test]
    fn commands_follow_the_state_and_hold_placeholders_only() -> TestResult {
        use AssistantSetupStepState as State;
        let active = plan(Vec::new());
        let command = |state, reason| {
            active.command_for(&AssistantSetupStep {
                reason,
                ..step(AssistantSetupStepId::SelectUia, state)
            })
        };
        let plan = "harw setup plan --in-plan --step select-uia --definition DEFINITION";
        for state in [
            State::Verified,
            State::Skipped,
            State::Unsupported,
            State::Draft,
            State::Preflight,
        ] {
            assert_eq!(command(state, None), None);
        }
        for state in [State::Running, State::Verifying, State::Uncertain] {
            assert_eq!(command(state, None), Some("harw setup next"));
        }
        assert_eq!(command(State::Blocked, None), Some("harw setup progress"));
        for state in [
            State::Failed,
            State::AwaitingInput,
            State::AwaitingApproval,
            State::Ready,
        ] {
            assert_eq!(command(state, None), Some(plan));
        }
        let drift = Some(AssistantSetupStepReason::Drift);
        assert_eq!(command(State::Verified, drift), Some(plan));
        for id in STEPS {
            let command = active
                .command_for(&step(id, State::Ready))
                .ok_or("operator command")?;
            let name = serde_json::to_value(id)?;
            let name = name.as_str().ok_or("step name")?.replace('_', "-");
            let mut words = command.split(' ').skip(5);
            assert_eq!(words.next(), Some(name.as_str()));
            for (index, word) in words.enumerate() {
                assert!(if index % 2 == 0 {
                    word.starts_with("--")
                } else {
                    word.bytes().all(|byte| byte.is_ascii_uppercase())
                });
            }
        }
        Ok(())
    }

    #[test]
    fn a_closed_plan_offers_only_its_open_results_and_a_way_to_a_new_plan() {
        use AssistantSetupPlanState as Plan;
        use AssistantSetupStepAction as Action;
        use AssistantSetupStepState as State;
        let mut steps = plan(Vec::new());
        let row = |state, reason| AssistantSetupStep {
            reason,
            ..step(AssistantSetupStepId::SelectUia, state)
        };
        let drift = Some(AssistantSetupStepReason::Drift);
        for state in [Plan::Cancelled, Plan::Stale] {
            steps.state = state;
            for open in [State::Running, State::Verifying, State::Uncertain] {
                let row = row(open, None);
                assert_eq!(steps.action_for(&row), Action::Reconcile);
                assert_eq!(steps.command_for(&row), Some("harw setup next"));
            }
            for (row, action) in [
                (row(State::Verified, None), Action::Nothing),
                (row(State::Skipped, None), Action::Nothing),
                (row(State::Unsupported, None), Action::Nothing),
                (row(State::Draft, None), Action::Wait),
                (row(State::Preflight, None), Action::Wait),
                (row(State::AwaitingInput, None), Action::Wait),
                (row(State::AwaitingApproval, None), Action::Wait),
                (row(State::Ready, None), Action::Wait),
                (row(State::Blocked, None), Action::Wait),
                (row(State::Failed, None), Action::Wait),
                (row(State::Verified, drift), Action::Wait),
            ] {
                assert_eq!(steps.action_for(&row), action);
                assert_eq!(steps.command_for(&row), None);
            }
        }
        let start = Some("harw setup start --topology TOPOLOGY");
        for (state, command) in [
            (Plan::NotStarted, start),
            (Plan::Active, None),
            (Plan::Complete, None),
            (Plan::Cancelled, start),
            (Plan::Stale, Some("harw setup cancel")),
            (Plan::Unknown, None),
        ] {
            steps.state = state;
            assert_eq!(steps.plan_command(), command);
        }
    }
}
