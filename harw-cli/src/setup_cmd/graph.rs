//! Fixed step graph above the single reviewed operations. Pure projection
//! of recorded receipts and fresh local observations. No I/O, no approval
//! and no identifier, path or endpoint in the result.

use std::collections::BTreeMap;

use clap::{ValueEnum, builder::PossibleValue};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    flow::{Evidence, Goal},
    journal::Phase,
    plan_store::SetupPlan,
};

/// The two commands that give a device the assistant's conversation. Both show
/// a preview first and take effect only when repeated with `--confirm TOKEN`.
pub(super) const MODEL_COMMAND: &str = "harw uia configure-personal-model --device DEVICE --instance INSTANCE --provider-id PROVIDER --model-id MODEL";
pub(super) const GRANT_COMMAND: &str = "harw uia grant-personal --device DEVICE --instance INSTANCE --read-conversation --send-messages";
/// Connects this computer to a server without a plan of its own.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(super) const JOIN_COMMAND: &str = "harw device join";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    /// Nur dieser Rechner, ohne Hintergrunddienst.
    ThisComputer,
    /// Dieser Rechner mit lokalem Gateway.
    ThisComputerWithGateway,
    /// Persönliche UIA mit ausgewähltem Modell und lokalem Gateway.
    PersonalAssistant,
    /// Persönliche UIA, die auch ein eigenes, bereits eingetragenes Gerät erreicht.
    PersonalAssistantWithDevices,
}

/// What `harw setup start` can begin. A client of an existing server needs no
/// plan, so this never becomes part of a stored one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartTarget {
    Plan(Topology),
    #[cfg(all(target_os = "linux", feature = "onion"))]
    ExistingServer,
}

impl ValueEnum for StartTarget {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Self::Plan(Topology::ThisComputer),
            Self::Plan(Topology::ThisComputerWithGateway),
            Self::Plan(Topology::PersonalAssistant),
            Self::Plan(Topology::PersonalAssistantWithDevices),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            Self::ExistingServer,
        ]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        match self {
            Self::Plan(topology) => topology.to_possible_value(),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            Self::ExistingServer => Some(
                PossibleValue::new("existing-server")
                    .help("Mit einem vorhandenen Server verbinden, ohne Plan für diesen Rechner"),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepId {
    /// Rechte am eigenen Home auf 0700 beschränken.
    ProtectHome,
    /// Lokales Home mit Profil und Speicher anlegen.
    Bootstrap,
    /// Provider und Modell als Profilstandard auswählen.
    SelectModel,
    /// Installierte UIA für das Profil auswählen.
    SelectUia,
    /// Modellliste am Provider prüfen.
    CheckProvider,
    /// Lokalen Sitzungsendpunkt prüfen.
    CheckGateway,
    /// Freigabe des vorhandenen Owner-Geräts prüfen.
    CheckDevice,
    /// Einrichtungsbeleg ins freigegebene Notizbuch übernehmen.
    Handoff,
    /// Gateway als Dienst des eigenen Benutzers einrichten.
    GatewayService,
    /// Onion-Identität für den Gerätezugang anlegen.
    OnionIdentity,
    /// Eine wartende Geräteanfrage freigeben.
    EnrollDevice,
    /// Mitgliedschaft für ein eingetragenes Gerät ausstellen.
    DeviceMembership,
    /// Persönliche UIA aus einer Definition anlegen.
    ProvisionAssistant,
    /// Gedächtnisbereich der persönlichen UIA auswählen.
    MemorySpace,
    /// Registrierten Projektordner freigeben.
    TrustProject,
    /// MCP-Server aktivieren oder lokale Programme prüfen.
    ToolsMcp,
    /// Verwaltungsseite und lokalen Listener prüfen.
    WebAccess,
}

impl StepId {
    fn goal(self) -> Goal {
        match self {
            Self::ProtectHome => Goal::ProtectHome,
            Self::Bootstrap => Goal::Bootstrap,
            Self::SelectModel => Goal::SelectModel,
            Self::SelectUia => Goal::SelectUia,
            Self::CheckProvider => Goal::CheckProvider,
            Self::CheckGateway => Goal::CheckGateway,
            Self::CheckDevice => Goal::CheckDevice,
            Self::Handoff => Goal::Handoff,
            Self::GatewayService => Goal::GatewayService,
            Self::OnionIdentity => Goal::OnionIdentity,
            Self::EnrollDevice => Goal::EnrollDevice,
            Self::DeviceMembership => Goal::DeviceMembership,
            Self::ProvisionAssistant => Goal::ProvisionAssistant,
            Self::MemorySpace => Goal::MemorySpace,
            Self::TrustProject => Goal::TrustProject,
            Self::ToolsMcp => Goal::ToolsMcp,
            Self::WebAccess => Goal::WebAccess,
        }
    }

    /// The value accepted by `--step`.
    pub(super) fn name(self) -> String {
        self.to_possible_value()
            .map(|value| value.get_name().to_owned())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Platform {
    Local,
    LinuxOnion,
}

impl Platform {
    pub(super) fn supported(self) -> bool {
        match self {
            Self::Local => cfg!(any(target_os = "linux", target_os = "macos")),
            Self::LinuxOnion => cfg!(all(target_os = "linux", feature = "onion")),
        }
    }
}

pub(super) struct StepSpec {
    pub(super) id: StepId,
    pub(super) goal: Goal,
    pub(super) depends_on: &'static [StepId],
    pub(super) required: bool,
    pub(super) platform: Platform,
    /// The native setting or command which owns this part of the setup.
    pub(super) native_target: &'static str,
    /// Placeholders only. The operator supplies the identifiers.
    pub(super) inputs: &'static str,
}

fn step(
    id: StepId,
    depends_on: &'static [StepId],
    required: bool,
    native_target: &'static str,
    inputs: &'static str,
) -> StepSpec {
    StepSpec {
        id,
        goal: id.goal(),
        depends_on,
        required,
        platform: match id {
            StepId::CheckDevice
            | StepId::Handoff
            | StepId::OnionIdentity
            | StepId::ProvisionAssistant
            | StepId::MemorySpace => Platform::LinuxOnion,
            _ => Platform::Local,
        },
        native_target,
        inputs,
    }
}

impl Topology {
    /// Every dependency precedes its dependents. Steps which change the
    /// configuration precede the probes, whose receipts drift with it.
    pub(super) fn steps(self) -> Vec<StepSpec> {
        use StepId::*;
        const MODEL: &str = "--provider PROVIDER --model-id MODEL";
        let assistant = matches!(
            self,
            Self::PersonalAssistant | Self::PersonalAssistantWithDevices
        );
        let mut steps = vec![
            step(ProtectHome, &[], true, "home_directory_mode_0700", ""),
            step(Bootstrap, &[ProtectHome], true, "harw init", ""),
            step(SelectModel, &[Bootstrap], assistant, "harw onboard", MODEL),
            step(
                SelectUia,
                &[Bootstrap],
                assistant,
                "harw uia new",
                "--definition DEFINITION",
            ),
            step(CheckProvider, &[SelectModel], false, "harw onboard", MODEL),
        ];
        if self != Self::ThisComputer {
            // A gateway started by hand answers the check just as well.
            steps.push(step(
                GatewayService,
                &[Bootstrap],
                false,
                "harw gateway install",
                "",
            ));
            steps.push(step(
                CheckGateway,
                &[Bootstrap],
                true,
                "harw gateway install",
                "",
            ));
        }
        if self == Self::PersonalAssistantWithDevices {
            // Each of these grants something of its own. None follows from
            // another, so none depends on another here.
            for (id, dependency, native, inputs) in [
                (
                    OnionIdentity,
                    &[Bootstrap],
                    "harw admin onion-client-identity provision",
                    "",
                ),
                (WebAccess, &[Bootstrap], "harw admin serve", ""),
                (
                    EnrollDevice,
                    &[Bootstrap],
                    if cfg!(all(target_os = "linux", feature = "onion")) {
                        "harw device requests"
                    } else {
                        "harw admin serve"
                    },
                    "--device DEVICE",
                ),
                (
                    DeviceMembership,
                    &[Bootstrap],
                    "harw admin membership issue",
                    "--device DEVICE",
                ),
                (
                    ProvisionAssistant,
                    &[SelectUia],
                    "harw uia provision-personal",
                    "--definition DEFINITION --device DEVICE",
                ),
                (
                    MemorySpace,
                    &[Bootstrap],
                    "harw uia memory",
                    "--instance INSTANCE --device DEVICE --space SPACE",
                ),
            ] {
                steps.push(step(id, dependency, false, native, inputs));
            }
            steps.push(step(
                CheckDevice,
                &[SelectUia, CheckGateway],
                true,
                "harw uia grant-personal",
                "--instance INSTANCE --device DEVICE",
            ));
            steps.push(step(
                Handoff,
                &[Bootstrap, CheckDevice],
                false,
                "harw uia notebook",
                "--instance INSTANCE --device DEVICE --source-receipt BOOTSTRAP",
            ));
        }
        steps.push(step(
            TrustProject,
            &[Bootstrap],
            false,
            "harw project trust",
            "--project PROJECT",
        ));
        steps.push(step(
            ToolsMcp,
            &[Bootstrap],
            false,
            "harw mcp setup",
            "[--server SERVER]",
        ));
        steps
    }

    pub(super) fn step_for(self, goal: Goal) -> Option<StepSpec> {
        self.steps().into_iter().find(|step| step.goal == goal)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StepState {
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

impl StepState {
    /// An admitted effect without a settled outcome.
    pub(super) fn in_flight(self) -> bool {
        matches!(self, Self::Running | Self::Verifying | Self::Uncertain)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlanState {
    NotStarted,
    Active,
    Complete,
    Cancelled,
    Stale,
}

/// A fresh, local and read-only look at one step.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Observation {
    Satisfied,
    Prepared {
        sensitive: bool,
    },
    NeedsInput,
    Unavailable,
    /// This host cannot carry out the step.
    Unsupported,
}

pub(super) struct Observations {
    pub(super) observed: i64,
    pub(super) scope_matches: bool,
    /// Another process holds the journal while an admitted receipt exists.
    pub(super) running: bool,
    pub(super) steps: BTreeMap<StepId, Observation>,
}

/// The parts of a validated receipt which matter here. `current` is None
/// when the local state cannot answer, which is distinct from a mismatch.
#[derive(Clone, Copy)]
pub(super) struct Recorded {
    pub(super) phase: Phase,
    pub(super) evidence: Evidence,
    pub(super) observed: i64,
    pub(super) current: Option<bool>,
}

#[derive(Serialize)]
pub(crate) struct Counts {
    pub(crate) required_total: usize,
    pub(crate) required_verified: usize,
    pub(crate) optional_total: usize,
    pub(crate) optional_verified: usize,
    pub(crate) skipped: usize,
}

#[derive(Serialize)]
pub(crate) struct StepProgress {
    pub(crate) id: StepId,
    pub(crate) required: bool,
    pub(crate) state: StepState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<Reason>,
    pub(crate) depends_on: &'static [StepId],
    pub(crate) native_target: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) receipt_id: Option<ContentDigest>,
    /// The time of the receipt, never the time of this projection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) observed_at_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) evidence: Option<Evidence>,
}

#[derive(Serialize)]
pub(crate) struct Progress {
    pub(crate) version: u8,
    pub(crate) state: PlanState,
    pub(crate) observed_at_unix: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) plan: Option<ContentDigest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) topology: Option<Topology>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) created_at_unix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) counts: Option<Counts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next: Option<StepId>,
    pub(crate) steps: Vec<StepProgress>,
}

impl Progress {
    /// Without a plan there is nothing to count. Do not report zeros.
    pub(super) fn not_started(now: i64) -> Self {
        Self {
            version: 1,
            state: PlanState::NotStarted,
            observed_at_unix: now,
            plan: None,
            topology: None,
            revision: None,
            created_at_unix: None,
            counts: None,
            next: None,
            steps: Vec::new(),
        }
    }

    pub(super) fn step(&self, id: StepId) -> Option<&StepProgress> {
        self.steps.iter().find(|step| step.id == id)
    }

    /// The same stable codes as the JSON form, aligned for reading.
    pub(crate) fn text(&self) -> String {
        let mut text = format!("state={}", code(&self.state));
        if let Some(topology) = &self.topology {
            text.push_str(" topology=");
            text.push_str(&code(topology));
        }
        if let Some(counts) = &self.counts {
            text.push_str(&format!(
                " required_verified={}/{} optional_verified={}/{} skipped={}",
                counts.required_verified,
                counts.required_total,
                counts.optional_verified,
                counts.optional_total,
                counts.skipped,
            ));
        }
        text.push('\n');
        if !self.steps.is_empty() {
            let rows: Vec<Vec<String>> = self
                .steps
                .iter()
                .map(|step| {
                    let need = if step.required {
                        "required"
                    } else {
                        "optional"
                    };
                    vec![
                        code(&step.id),
                        need.to_owned(),
                        code(&step.state),
                        code(&step.reason),
                        step.native_target.to_owned(),
                    ]
                })
                .collect();
            text.push_str(&crate::output::render_table(
                &["STEP", "NEED", "STATE", "REASON", "NATIVE"],
                &rows,
            ));
        }
        text
    }
}

fn code(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "-".to_owned())
}

/// `receipts` holds None for a recorded ID without a usable receipt. A
/// success is only ever derived from evidence, never stored in the plan.
pub(super) fn project(
    plan: &SetupPlan,
    receipts: &BTreeMap<StepId, Option<Recorded>>,
    observations: &Observations,
) -> Progress {
    let mut steps: Vec<StepProgress> = Vec::new();
    for spec in plan.topology.steps() {
        let recorded = receipts.get(&spec.id);
        let (state, reason) = classify(&spec, plan, recorded, observations, &steps);
        let receipt = recorded.and_then(Option::as_ref);
        steps.push(StepProgress {
            id: spec.id,
            required: spec.required,
            state,
            reason,
            depends_on: spec.depends_on,
            native_target: spec.native_target,
            receipt_id: plan.receipts.get(&spec.id).copied(),
            observed_at_unix: receipt.map(|receipt| receipt.observed),
            evidence: receipt.map(|receipt| receipt.evidence),
        });
    }
    let count = |required: bool, verified: bool| {
        steps
            .iter()
            .filter(|step| {
                step.required == required && (!verified || step.state == StepState::Verified)
            })
            .count()
    };
    let counts = Counts {
        required_total: count(true, false),
        required_verified: count(true, true),
        optional_total: count(false, false),
        optional_verified: count(false, true),
        skipped: steps
            .iter()
            .filter(|step| step.state == StepState::Skipped)
            .count(),
    };
    let state = if plan.cancelled {
        PlanState::Cancelled
    } else if !observations.scope_matches {
        PlanState::Stale
    } else if counts.required_verified == counts.required_total
        && !steps.iter().any(|step| step.state.in_flight())
    {
        PlanState::Complete
    } else {
        PlanState::Active
    };
    Progress {
        version: 1,
        state,
        observed_at_unix: observations.observed,
        plan: Some(plan.id),
        topology: Some(plan.topology),
        revision: Some(plan.revision),
        created_at_unix: Some(plan.created),
        counts: Some(counts),
        next: next(state, &steps),
        steps,
    }
}

fn next(state: PlanState, steps: &[StepProgress]) -> Option<StepId> {
    let last = match state {
        PlanState::Active => 3,
        PlanState::Cancelled | PlanState::Stale => 0,
        PlanState::Complete | PlanState::NotStarted => return None,
    };
    steps
        .iter()
        .filter_map(|step| {
            let rank = match step.state {
                StepState::Running | StepState::Verifying | StepState::Uncertain => 0,
                StepState::AwaitingInput
                | StepState::AwaitingApproval
                | StepState::Ready
                | StepState::Preflight => 1,
                StepState::Failed => 2,
                StepState::Blocked if step.reason == Some(Reason::LocalCheckFailed) => 3,
                _ => return None,
            };
            (rank <= last).then_some((rank, step.id))
        })
        // The first of several equal ranks wins, so graph order decides.
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, id)| id)
}

/// The first matching rule wins. `before` holds the already classified
/// predecessors, which include every dependency.
fn classify(
    spec: &StepSpec,
    plan: &SetupPlan,
    recorded: Option<&Option<Recorded>>,
    observations: &Observations,
    before: &[StepProgress],
) -> (StepState, Option<Reason>) {
    let seen = observations.steps.get(&spec.id).copied();
    let satisfied = seen == Some(Observation::Satisfied);
    let receipt = recorded.and_then(Option::as_ref);
    if let Some(receipt) = receipt
        && receipt.phase == Phase::Admitted
    {
        return if observations.running {
            (StepState::Running, None)
        } else if receipt.current == Some(true) {
            (StepState::Verifying, Some(Reason::EffectObserved))
        } else {
            (StepState::Uncertain, Some(Reason::OutcomeUnknown))
        };
    }
    if matches!(recorded, Some(None)) && !satisfied {
        return (StepState::Uncertain, Some(Reason::ReceiptUnavailable));
    }
    if !spec.platform.supported() || seen == Some(Observation::Unsupported) {
        return (StepState::Unsupported, Some(Reason::PlatformUnsupported));
    }
    if plan.skipped.contains(&spec.id) {
        return (StepState::Skipped, None);
    }
    let dependencies = || {
        before
            .iter()
            .filter(|step| spec.depends_on.contains(&step.id))
    };
    for (state, reason) in [
        (StepState::Skipped, Reason::DependencySkipped),
        (StepState::Unsupported, Reason::DependencyUnsupported),
    ] {
        if dependencies().any(|step| step.state == state || step.reason == Some(reason)) {
            return (StepState::Blocked, Some(reason));
        }
    }
    match receipt {
        Some(receipt) if receipt.phase == Phase::Verified => match receipt.current {
            Some(true) => return (StepState::Verified, None),
            // The identifiers are not stored, so nothing can be compared.
            None if seen == Some(Observation::NeedsInput) => {
                return (StepState::Verified, Some(Reason::ReceiptOnly));
            }
            _ => {}
        },
        None if satisfied => return (StepState::Verified, Some(Reason::AlreadySatisfied)),
        _ => {}
    }
    if dependencies().any(|step| step.state != StepState::Verified) {
        return (StepState::Draft, Some(Reason::DependencyOpen));
    }
    if receipt
        .is_some_and(|receipt| receipt.phase == Phase::Blocked && receipt.current != Some(false))
    {
        return (StepState::Failed, Some(Reason::ProbeNegative));
    }
    // Only terminal receipts remain here. They no longer match.
    let drift = receipt.map(|_| Reason::Drift);
    match seen {
        None => (StepState::Preflight, Some(Reason::LocalCheckPending)),
        Some(Observation::Unsupported) => {
            (StepState::Unsupported, Some(Reason::PlatformUnsupported))
        }
        Some(Observation::Unavailable) => (StepState::Blocked, Some(Reason::LocalCheckFailed)),
        Some(Observation::NeedsInput) => (
            StepState::AwaitingInput,
            drift.or(Some(Reason::InputRequired)),
        ),
        Some(Observation::Prepared { sensitive: true }) => (StepState::AwaitingApproval, drift),
        Some(Observation::Prepared { sensitive: false } | Observation::Satisfied) => {
            (StepState::Ready, drift)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    const ALL: [Topology; 4] = [
        Topology::ThisComputer,
        Topology::ThisComputerWithGateway,
        Topology::PersonalAssistant,
        Topology::PersonalAssistantWithDevices,
    ];
    const PREPARED: Observation = Observation::Prepared { sensitive: true };

    fn plan(topology: Topology) -> SetupPlan {
        SetupPlan {
            version: 1,
            id: ContentDigest::of(b"plan"),
            topology,
            scope: ContentDigest::of(b"scope"),
            created: 10,
            skipped: BTreeSet::new(),
            receipts: BTreeMap::new(),
            revision: 1,
            cancelled: false,
        }
    }

    #[test]
    fn a_start_offers_every_plan_and_an_existing_server() -> TestResult {
        let names = StartTarget::value_variants()
            .iter()
            .map(|target| -> TestResult<String> {
                Ok(target
                    .to_possible_value()
                    .ok_or("a hidden start")?
                    .get_name()
                    .to_owned())
            })
            .collect::<TestResult<Vec<_>>>()?;
        let mut expected = Vec::new();
        for topology in Topology::value_variants() {
            let value = topology.to_possible_value().ok_or("a hidden plan")?;
            assert_eq!(
                StartTarget::from_str(value.get_name(), false)?,
                StartTarget::Plan(*topology)
            );
            expected.push(value.get_name().to_owned());
        }
        assert_eq!(expected.len(), ALL.len());
        if cfg!(all(target_os = "linux", feature = "onion")) {
            expected.push("existing-server".to_owned());
        }
        assert_eq!(names, expected);
        Ok(())
    }

    #[test]
    fn the_device_plan_names_the_steps_for_grant_and_model() -> TestResult {
        let steps = Topology::PersonalAssistantWithDevices.steps();
        let check = steps
            .iter()
            .find(|step| step.id == StepId::CheckDevice)
            .ok_or("no device check")?;
        assert_eq!(check.native_target, "harw uia grant-personal");
        assert!(GRANT_COMMAND.starts_with(check.native_target));
        for command in [MODEL_COMMAND, GRANT_COMMAND] {
            assert!(command.contains(" --device DEVICE --instance INSTANCE "));
            assert!(!command.contains("--confirm"));
        }
        Ok(())
    }

    // Home and profile are ready, everything else has the given state.
    fn seen(rest: &[(StepId, Observation)]) -> Observations {
        let mut steps = BTreeMap::from([
            (StepId::ProtectHome, Observation::Satisfied),
            (StepId::Bootstrap, Observation::Satisfied),
        ]);
        steps.extend(rest.iter().copied());
        Observations {
            observed: 20,
            scope_matches: true,
            running: false,
            steps,
        }
    }

    fn receipt(phase: Phase, evidence: Evidence, current: Option<bool>) -> Option<Recorded> {
        Some(Recorded {
            phase,
            evidence,
            observed: 15,
            current,
        })
    }

    fn state(progress: &Progress, id: StepId) -> Option<(StepState, Option<Reason>)> {
        progress.step(id).map(|step| (step.state, step.reason))
    }

    // One step with satisfied dependencies.
    fn model(
        recorded: Option<Option<Recorded>>,
        observation: Observation,
        running: bool,
    ) -> Option<(StepState, Option<Reason>)> {
        let mut observations = seen(&[(StepId::SelectModel, observation)]);
        observations.running = running;
        let receipts = recorded
            .map(|entry| (StepId::SelectModel, entry))
            .into_iter()
            .collect();
        state(
            &project(&plan(Topology::ThisComputer), &receipts, &observations),
            StepId::SelectModel,
        )
    }

    #[test]
    fn dependencies_precede_their_steps_and_required_steps_never_need_an_optional_one() {
        for topology in ALL {
            let steps = topology.steps();
            for (index, step) in steps.iter().enumerate() {
                for id in step.depends_on {
                    assert!(
                        steps[..index]
                            .iter()
                            .any(|prior| prior.id == *id && (prior.required || !step.required)),
                        "{topology:?}: {:?} needs {id:?}",
                        step.id
                    );
                }
            }
        }
    }

    #[test]
    fn every_step_is_named_like_its_goal_and_added_steps_stay_optional() -> TestResult {
        let mut seen = BTreeSet::new();
        for topology in ALL {
            for step in topology.steps() {
                assert!(seen.insert((topology, step.id)), "{:?}", step.id);
                let goal = step.goal.to_possible_value().ok_or("hidden goal")?;
                assert_eq!(step.id.name(), goal.get_name());
                if step.id >= StepId::GatewayService {
                    assert!(!step.required, "{topology:?}: {:?}", step.id);
                }
            }
        }
        for id in StepId::value_variants() {
            assert!(
                seen.contains(&(Topology::PersonalAssistantWithDevices, *id)),
                "{id:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn an_unsupported_host_never_hides_an_unsettled_effect() {
        let unsupported = Some((StepState::Unsupported, Some(Reason::PlatformUnsupported)));
        assert_eq!(model(None, Observation::Unsupported, false), unsupported);
        assert_eq!(
            model(
                Some(receipt(
                    Phase::Verified,
                    Evidence::ProfileModelSelected,
                    Some(true)
                )),
                Observation::Unsupported,
                false
            ),
            unsupported
        );
        assert_eq!(
            model(
                Some(receipt(Phase::Admitted, Evidence::Uncertain, None)),
                Observation::Unsupported,
                false
            ),
            Some((StepState::Uncertain, Some(Reason::OutcomeUnknown)))
        );
        assert_eq!(
            model(Some(None), Observation::Unsupported, false),
            Some((StepState::Uncertain, Some(Reason::ReceiptUnavailable)))
        );
    }

    #[test]
    fn an_admitted_receipt_is_never_success() {
        let admitted = |current| Some(receipt(Phase::Admitted, Evidence::Uncertain, current));
        assert_eq!(
            model(admitted(Some(true)), PREPARED, true),
            Some((StepState::Running, None))
        );
        assert_eq!(
            model(admitted(Some(true)), Observation::Satisfied, false),
            Some((StepState::Verifying, Some(Reason::EffectObserved)))
        );
        for current in [None, Some(false)] {
            assert_eq!(
                model(admitted(current), Observation::Satisfied, false),
                Some((StepState::Uncertain, Some(Reason::OutcomeUnknown)))
            );
        }
    }

    #[test]
    fn an_unusable_receipt_stays_uncertain_unless_the_target_is_observed() {
        assert_eq!(
            model(Some(None), PREPARED, false),
            Some((StepState::Uncertain, Some(Reason::ReceiptUnavailable)))
        );
        assert_eq!(
            model(Some(None), Observation::Satisfied, false),
            Some((StepState::Verified, Some(Reason::AlreadySatisfied)))
        );
    }

    #[test]
    fn verified_needs_a_current_receipt_and_drift_reopens_the_step() {
        let verified = |current| {
            Some(receipt(
                Phase::Verified,
                Evidence::ProfileModelSelected,
                current,
            ))
        };
        assert_eq!(
            model(verified(Some(true)), Observation::Satisfied, false),
            Some((StepState::Verified, None))
        );
        assert_eq!(
            model(verified(None), Observation::NeedsInput, false),
            Some((StepState::Verified, Some(Reason::ReceiptOnly)))
        );
        for (observation, expected) in [
            (PREPARED, StepState::AwaitingApproval),
            (Observation::Satisfied, StepState::Ready),
            (Observation::NeedsInput, StepState::AwaitingInput),
        ] {
            assert_eq!(
                model(verified(Some(false)), observation, false),
                Some((expected, Some(Reason::Drift)))
            );
        }
    }

    #[test]
    fn a_negative_probe_fails_until_its_target_changes() {
        let blocked = |current| Some(receipt(Phase::Blocked, Evidence::ModelMissing, current));
        assert_eq!(
            model(blocked(Some(true)), PREPARED, false),
            Some((StepState::Failed, Some(Reason::ProbeNegative)))
        );
        assert_eq!(
            model(blocked(Some(false)), PREPARED, false),
            Some((StepState::AwaitingApproval, Some(Reason::Drift)))
        );
    }

    #[test]
    fn a_fresh_step_follows_its_local_observation() {
        for (observation, expected) in [
            (
                Observation::Satisfied,
                (StepState::Verified, Some(Reason::AlreadySatisfied)),
            ),
            (PREPARED, (StepState::AwaitingApproval, None)),
            (
                Observation::Prepared { sensitive: false },
                (StepState::Ready, None),
            ),
            (
                Observation::NeedsInput,
                (StepState::AwaitingInput, Some(Reason::InputRequired)),
            ),
            (
                Observation::Unavailable,
                (StepState::Blocked, Some(Reason::LocalCheckFailed)),
            ),
        ] {
            assert_eq!(model(None, observation, false), Some(expected));
        }
        let progress = project(
            &plan(Topology::ThisComputer),
            &BTreeMap::new(),
            &seen(&[(StepId::CheckProvider, PREPARED)]),
        );
        assert_eq!(
            state(&progress, StepId::SelectModel),
            Some((StepState::Preflight, Some(Reason::LocalCheckPending)))
        );
        assert_eq!(
            state(&progress, StepId::CheckProvider),
            Some((StepState::Draft, Some(Reason::DependencyOpen)))
        );
    }

    #[test]
    fn skipping_blocks_dependents_with_a_reason() {
        let mut plan = plan(Topology::ThisComputer);
        plan.skipped.insert(StepId::SelectModel);
        let progress = project(
            &plan,
            &BTreeMap::new(),
            &seen(&[
                (StepId::SelectModel, Observation::NeedsInput),
                (StepId::CheckProvider, PREPARED),
            ]),
        );
        assert_eq!(
            state(&progress, StepId::SelectModel),
            Some((StepState::Skipped, None))
        );
        assert_eq!(
            state(&progress, StepId::CheckProvider),
            Some((StepState::Blocked, Some(Reason::DependencySkipped)))
        );
        assert!(progress.counts.is_some_and(|counts| counts.skipped == 1));
    }

    #[test]
    fn device_steps_need_the_supported_build() {
        let progress = project(
            &plan(Topology::PersonalAssistantWithDevices),
            &BTreeMap::new(),
            &seen(&[
                (StepId::SelectUia, Observation::Satisfied),
                (StepId::CheckGateway, PREPARED),
            ]),
        );
        let (device, handoff) = if cfg!(all(target_os = "linux", feature = "onion")) {
            (
                (StepState::Draft, Some(Reason::DependencyOpen)),
                (StepState::Draft, Some(Reason::DependencyOpen)),
            )
        } else {
            let unsupported = (StepState::Unsupported, Some(Reason::PlatformUnsupported));
            (unsupported, unsupported)
        };
        assert_eq!(state(&progress, StepId::CheckDevice), Some(device));
        assert_eq!(state(&progress, StepId::Handoff), Some(handoff));
    }

    #[test]
    fn plan_state_and_next_step_prefer_an_unsettled_effect() {
        let base = plan(Topology::ThisComputerWithGateway);
        let observations = seen(&[
            (StepId::SelectModel, Observation::NeedsInput),
            (StepId::SelectUia, Observation::NeedsInput),
            (StepId::CheckGateway, PREPARED),
        ]);
        let open = project(&base, &BTreeMap::new(), &observations);
        assert_eq!(open.state, PlanState::Active);
        assert_eq!(open.next, Some(StepId::SelectModel));

        let uncertain = BTreeMap::from([(
            StepId::CheckGateway,
            receipt(Phase::Admitted, Evidence::Uncertain, Some(false)),
        )]);
        assert_eq!(
            project(&base, &uncertain, &observations).next,
            Some(StepId::CheckGateway)
        );
        let mut cancelled = plan(Topology::ThisComputerWithGateway);
        cancelled.cancelled = true;
        let ended = project(&cancelled, &uncertain, &observations);
        assert_eq!(ended.state, PlanState::Cancelled);
        assert_eq!(ended.next, Some(StepId::CheckGateway));
        assert_eq!(
            project(&cancelled, &BTreeMap::new(), &observations).next,
            None
        );

        let verified = BTreeMap::from([(
            StepId::CheckGateway,
            receipt(Phase::Verified, Evidence::LocalSessionHello, Some(true)),
        )]);
        let complete = project(&base, &verified, &observations);
        assert_eq!(complete.state, PlanState::Complete);
        assert_eq!(complete.next, None);
        let stale = Observations {
            scope_matches: false,
            ..observations
        };
        assert_eq!(project(&base, &verified, &stale).state, PlanState::Stale);
    }

    #[test]
    fn without_a_plan_nothing_is_counted() -> TestResult {
        let progress = Progress::not_started(20);
        let json = serde_json::to_value(&progress)?;
        assert_eq!(json["state"], "not_started");
        for absent in ["counts", "plan", "topology", "next"] {
            assert!(json.get(absent).is_none(), "{absent}");
        }
        assert_eq!(progress.text(), "state=not_started\n");
        Ok(())
    }

    #[test]
    fn the_text_view_uses_the_json_codes() {
        let progress = project(
            &plan(Topology::ThisComputer),
            &BTreeMap::new(),
            &seen(&[(StepId::SelectModel, Observation::NeedsInput)]),
        );
        let text = progress.text();
        assert!(text.starts_with(
            "state=complete topology=this_computer required_verified=2/2 optional_verified=0/5 skipped=0\n"
        ));
        assert!(text.contains("select_model"));
        assert!(text.contains("input_required"));
    }
}
