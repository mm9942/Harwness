//! Operator commands only. Admission and evidence are separate. A plan is
//! stateless until its exact local confirmation, including any required
//! endpoint approval. No operation here is registered as a model tool.

use std::{
    collections::BTreeMap,
    fs::File,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::Path,
    pin::Pin,
};

use clap::{Args, ValueEnum};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::SetupAction;

use super::{
    bootstrap,
    graph::{
        self, GRANT_COMMAND, MODEL_COMMAND, Observation, Observations, PlanState, Progress,
        Recorded, StartTarget, StepState,
    },
    journal::{Journal, Phase, Receipt},
    local::{CHANGED, Identity, STORAGE, Site, digest, private},
    personal,
    plan_store::{self, SetupPlan},
    probe, proposals, selection, steps,
};

pub(super) const PLAN_TTL: i64 = 10 * 60;
const APPROVAL_TTL: i64 = 90;
pub(super) const BAD_ARGS: &str = "Nur die zum gewählten Einrichtungsziel gehörenden Kennungen angeben. Keine Schlüssel oder URLs verwenden.";
const NOT_IN_PLAN: &str =
    "Dieser Schritt gehört nicht zum aktiven Einrichtungsplan. Mit harw setup progress prüfen.";
const STEP_CLOSED: &str = "Dieser Schritt ist im Einrichtungsplan noch nicht offen oder zuerst abzugleichen. Mit harw setup next prüfen.";
const OTHER_SELECTION: &str =
    "Diese Prüfung passt nicht zur aktuellen Auswahl des Profils. Zuerst die Auswahl ändern.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Goal {
    /// Leeres lokales Home mit Profil, Speicher und deaktiviertem Katalog anlegen.
    Bootstrap,
    /// Nur die Rechte am eigenen Home auf 0700 einschränken.
    ProtectHome,
    /// Vorhandenen Provider und Modell als Profilstandard auswählen.
    SelectModel,
    /// Installierte, benannte UIA für das Profil auswählen.
    SelectUia,
    /// Nur die zuvor ausgewählten Profilfelder anhand eines geprüften Belegs zurücksetzen.
    RestoreSelection,
    /// Die Modellliste am geprüften Provider abrufen, ohne Modellaufruf.
    CheckProvider,
    /// Lokalen Sitzungsendpunkt mit session.hello prüfen.
    CheckGateway,
    /// Owner-Mitgliedschaft, Coordinator, UIA und aktuelle Sendefreigabe prüfen.
    CheckDevice,
    /// Einen geprüften lokalen Einrichtungsbeleg ins freigegebene Notizbuch übernehmen.
    Handoff,
    /// Gateway als Dienst des eigenen Benutzers einrichten und starten.
    GatewayService,
    /// Onion-Identität für den Gerätezugang einmalig anlegen, ohne sie zu veröffentlichen.
    OnionIdentity,
    /// Eine wartende Geräteanfrage mit der kleinsten Stufe freigeben.
    EnrollDevice,
    /// Einem eingetragenen Gerät eine Benutzermitgliedschaft ausstellen.
    DeviceMembership,
    /// Persönliche UIA aus einer installierten Definition anlegen, ohne Gerätefreigabe.
    ProvisionAssistant,
    /// Privaten Gedächtnisbereich der persönlichen UIA für ein Gerät auswählen.
    MemorySpace,
    /// Einen registrierten Projektordner mit dem geprüften Inhalt freigeben.
    TrustProject,
    /// Konfigurierten MCP-Server aktivieren oder die lokalen Programme prüfen.
    ToolsMcp,
    /// Konfiguration und lokalen Listener der Verwaltungsseite prüfen.
    WebAccess,
}

/// The CLI accepts identifiers only. No path, URL, shell expression, generic
/// config setter, credential field or enrollment override is an operation.
#[derive(Debug, Clone, Args, Serialize)]
pub struct PlanArgs {
    #[arg(long = "step", value_enum, default_value = "bootstrap")]
    pub(super) goal: Goal,
    /// Kennung eines bereits eingerichteten, aktivierten Providers.
    #[arg(long, value_name = "ID")]
    pub(super) provider: Option<String>,
    /// Konkrete Modell-ID aus dem lokalen Katalog des Providers.
    #[arg(long = "model-id", value_name = "ID")]
    pub(super) model: Option<String>,
    /// Installierte UIA. Bei handoff zusätzlich ihre Auswahl als Profilstandard vorschlagen.
    #[arg(long, value_name = "ID")]
    pub(super) definition: Option<String>,
    /// Mitgliedschaft des vorhandenen Owner-Geräts.
    #[arg(long, value_name = "ID")]
    pub(super) device: Option<String>,
    /// Exakte Instanz der persönlichen UIA.
    #[arg(long, value_name = "ID")]
    pub(super) instance: Option<String>,
    /// Bootstrap-Beleg, bei handoff mit Vorschlag auch Home-Schutz, oder ursprünglicher Auswahlbeleg für restore-selection.
    #[arg(long, value_name = "ID")]
    pub(super) source_receipt: Option<ContentDigest>,
    /// Kurzlebige Prüfreferenz eines Vorschlags aus setup proposals oder vom eigenen Gerät. Verleiht keine Freigabe.
    #[arg(long, value_name = "REFERENCE", value_parser = parse_proposal)]
    #[serde(skip)]
    pub(super) expect_proposal: Option<ExpectedProposal>,
    // Absent identifiers stay out of the digest, so that the requests of
    // the older goals keep their identity.
    /// Kennung eines registrierten Projekts.
    #[arg(long, value_name = "ID")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) project: Option<String>,
    /// Name des Gedächtnisbereichs.
    #[arg(long, value_name = "ID")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) space: Option<String>,
    /// Name eines konfigurierten MCP-Servers. Ohne Angabe werden alle aktiven geprüft.
    #[arg(long, value_name = "ID")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) server: Option<String>,
    /// Bei handoff auch die Schritte des Einrichtungsplans mit genau diesem Gerät teilen, bis zum Widerruf.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) share_steps: bool,
    /// Bei handoff den vorgemerkten Vorschlag dieses Schritts mit genau diesem Gerät teilen. Benötigt --expect-proposal.
    #[arg(long, value_enum, value_name = "STEP")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) offer: Option<Goal>,
}

// Keep the comparison separate from the selection identity, so that a
// later rollback can still reconstruct the original request from the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectedProposal {
    pub(super) expires: i64,
    pub(super) reference: ContentDigest,
}

pub(super) fn parse_proposal(raw: &str) -> Result<ExpectedProposal, String> {
    let (until, key) = raw.split_once('.').ok_or(BAD_ARGS)?;
    let expires: i64 = until.parse().map_err(|_| BAD_ARGS)?;
    let reference: ContentDigest = key.parse().map_err(|_| BAD_ARGS)?;
    if expires <= 0 || raw != format!("{expires}.{reference}") {
        return Err(BAD_ARGS.into());
    }
    Ok(ExpectedProposal { expires, reference })
}

/// `--in-plan` is separate from the request, whose digest identifies the
/// target and must not depend on how the step was started.
#[derive(Debug, Clone, Args)]
pub struct PlanCommand {
    /// Ziel und Kennungen des Schritts.
    #[command(flatten)]
    pub(super) request: PlanArgs,
    /// Schritt an den aktiven Einrichtungsplan binden. Verleiht keine Freigabe.
    #[arg(long)]
    pub(super) in_plan: bool,
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    /// Ziel und Kennungen genau wie in der Vorschau wiederholen.
    #[command(flatten)]
    request: PlanArgs,
    /// Kurzlebige Planbestätigung aus setup plan.
    #[arg(long, value_name = "PLAN")]
    confirm: String,
    /// Für sensible Schritte zusätzliche Freigabe aus der zweiten Vorschau.
    #[arg(long, value_name = "STEP")]
    approve_effect: Option<String>,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Ziel und Kennungen wie beim ursprünglichen Auftrag.
    #[command(flatten)]
    request: PlanArgs,
    /// Prüft den Beleg am selben lokalen Ziel, ohne einen Aufruf zu wiederholen.
    #[arg(long, value_name = "ID")]
    receipt: Option<ContentDigest>,
}

impl PlanArgs {
    pub(super) fn new(goal: Goal) -> Self {
        Self {
            goal,
            provider: None,
            model: None,
            definition: None,
            device: None,
            instance: None,
            source_receipt: None,
            expect_proposal: None,
            project: None,
            space: None,
            server: None,
            share_steps: false,
            offer: None,
        }
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        adapter(self.goal).validate(self)?;
        for id in [
            &self.provider,
            &self.model,
            &self.definition,
            &self.device,
            &self.instance,
            &self.project,
            &self.space,
            &self.server,
        ]
        .into_iter()
        .flatten()
        {
            if id.is_empty()
                || id.len() > 200
                || id.contains("..")
                || id.contains("//")
                || harw_memory::facts::redact(id) != *id
                || id.starts_with(['/', '.'])
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/@+".contains(&b))
            {
                return Err(BAD_ARGS.into());
            }
        }
        Ok(())
    }

    pub(super) fn model_ids(&self) -> Result<(&str, &str), String> {
        Ok((
            self.provider.as_deref().ok_or(BAD_ARGS)?,
            self.model.as_deref().ok_or(BAD_ARGS)?,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Evidence {
    BootstrapReady,
    HomePrivate,
    ProfileModelSelected,
    ProfileUiaSelected,
    SelectionRestored,
    ModelListed,
    ModelMissing,
    CatalogIncomplete,
    CredentialUnavailable,
    CredentialRejected,
    EndpointUnavailable,
    InvalidResponse,
    LocalSessionHello,
    DeviceAuthorized,
    SetupNoteSaved,
    Uncertain,
    GatewayServiceRunning,
    OnionIdentityReady,
    DeviceEnrolled,
    MembershipIssued,
    AssistantProvisioned,
    MemorySpaceSelected,
    ProjectTrusted,
    McpServerEnabled,
    ToolsVerified,
    WebAccessReady,
    MemorySpaceUnselected,
    LocalToolMissing,
    /// Refused before any effect. The reviewed state is unchanged.
    NotApplied,
}

impl Evidence {
    pub(super) fn verified(self) -> bool {
        matches!(
            self,
            Self::BootstrapReady
                | Self::HomePrivate
                | Self::ProfileModelSelected
                | Self::ProfileUiaSelected
                | Self::SelectionRestored
                | Self::ModelListed
                | Self::LocalSessionHello
                | Self::DeviceAuthorized
                | Self::SetupNoteSaved
                | Self::GatewayServiceRunning
                | Self::OnionIdentityReady
                | Self::DeviceEnrolled
                | Self::MembershipIssued
                | Self::AssistantProvisioned
                | Self::MemorySpaceSelected
                | Self::ProjectTrusted
                | Self::McpServerEnabled
                | Self::ToolsVerified
                | Self::WebAccessReady
        )
    }

    pub(super) fn next(self) -> &'static str {
        match self {
            Self::BootstrapReady => "harw_onboard_or_skip",
            Self::ProfileModelSelected
            | Self::ProfileUiaSelected
            | Self::SelectionRestored
            | Self::McpServerEnabled => "next_start_only_verify_connection_separately",
            Self::HomePrivate => "harw_setup_status",
            Self::CredentialUnavailable | Self::CredentialRejected => {
                "repair_reference_in_trusted_provider_setup_then_replan"
            }
            Self::ModelMissing => "review_provider_catalog_then_replan",
            Self::CatalogIncomplete => "check_remaining_models_in_native_provider_setup",
            Self::EndpointUnavailable => "check_endpoint_and_service_then_replan",
            Self::InvalidResponse => "review_endpoint_compatibility_then_replan",
            Self::ModelListed => "model_list_only_inference_not_tested",
            Self::LocalSessionHello | Self::GatewayServiceRunning => {
                "session_hello_only_remote_readiness_not_tested"
            }
            Self::DeviceAuthorized => "permission_only_client_attachment_not_tested",
            Self::SetupNoteSaved => "review_in_scoped_notebook",
            Self::Uncertain => "verify_original_receipt_before_new_admission",
            Self::OnionIdentityReady => "publication_not_tested_start_gateway",
            // The running gateway takes over a request that was approved.
            Self::DeviceEnrolled if cfg!(all(target_os = "linux", feature = "onion")) => {
                "issue_membership_separately"
            }
            Self::DeviceEnrolled => "restart_gateway_then_issue_membership_separately",
            Self::MembershipIssued => "no_assistant_grant_created",
            Self::AssistantProvisioned => "grant_device_access_separately",
            Self::MemorySpaceSelected => "no_record_grants_created",
            Self::MemorySpaceUnselected => "space_exists_select_with_new_plan",
            Self::ProjectTrusted => "harw_project_status",
            Self::ToolsVerified => "local_configuration_only_endpoint_not_tested",
            Self::LocalToolMissing => "install_missing_tool_then_replan",
            Self::WebAccessReady => "configuration_and_local_listener_only",
            Self::NotApplied => "nothing_changed_review_and_replan",
        }
    }
}

/// Only this redacted snapshot and opaque digests enter the bootstrap journal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    pub(super) version: u8,
    pub(super) nonce: ContentDigest,
    pub(super) issued: i64,
    pub(super) scope: ContentDigest,
    pub(super) goal: Goal,
    pub(super) request: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) expected: Option<ExpectedProposal>,
    pub(super) root: Option<Identity>,
    pub(super) before: ContentDigest,
    pub(super) after: Option<ContentDigest>,
    pub(super) satisfied: bool,
    /// The setup plan in which this step was previewed. Absent for a single
    /// step, so that existing receipts keep their identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) plan: Option<ContentDigest>,
}

impl Review {
    fn deadline(&self) -> i64 {
        let expiry = self.issued.saturating_add(PLAN_TTL);
        self.expected
            .map_or(expiry, |expected| expiry.min(expected.expires))
    }

    pub(super) fn id(&self) -> Result<ContentDigest, String> {
        digest(&("harw.setup.plan/v1", self))
    }

    fn sensitive(&self) -> bool {
        self.goal != Goal::Bootstrap && !self.satisfied
    }

    fn confirm(&self) -> Result<String, String> {
        Ok(format!("{}.{}.{}", self.nonce, self.issued, self.id()?))
    }

    fn binds(&self, site: &Site, args: &PlanArgs) -> Result<(), String> {
        if self.scope != site.scope
            || self.goal != args.goal
            || self.request != digest(args)?
            || self.expected != args.expect_proposal
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

pub(super) struct Change {
    pub(super) before: ContentDigest,
    pub(super) after: Option<ContentDigest>,
    pub(super) satisfied: bool,
    pub(super) preview: Value,
}

impl Change {
    pub(super) fn check(before: ContentDigest, preview: Value) -> Self {
        Self {
            before,
            after: None,
            satisfied: false,
            preview,
        }
    }
}

/// The identifiers which belong to a step. Every other one is refused.
#[derive(Clone, Copy)]
pub(super) struct Identifiers {
    pub(super) model: bool,
    /// None where the definition is optional.
    pub(super) definition: Option<bool>,
    pub(super) device: bool,
    pub(super) instance: bool,
    pub(super) source: bool,
    pub(super) project: bool,
    pub(super) space: bool,
    /// None where the server is optional.
    pub(super) server: Option<bool>,
}

pub(super) const NO_IDENTIFIERS: Identifiers = Identifiers {
    model: false,
    definition: Some(false),
    device: false,
    instance: false,
    source: false,
    project: false,
    space: false,
    server: Some(false),
};

impl Identifiers {
    pub(super) fn check(self, args: &PlanArgs) -> Result<(), String> {
        // The offered step brings its own identifiers. An installed UIA keeps
        // its older way with the definition.
        let model = self.model
            || args
                .offer
                .is_some_and(|goal| matches!(goal, Goal::SelectModel | Goal::CheckProvider));
        let keyed = proposals::proposable(args.goal)
            || (args.goal == Goal::Handoff && args.offer.is_some());
        if args.provider.is_some() != model
            || args.model.is_some() != model
            || self
                .definition
                .is_some_and(|definition| args.definition.is_some() != definition)
            || (args.expect_proposal.is_some() && !keyed)
            || args.offer.is_some_and(|goal| {
                args.goal != Goal::Handoff
                    || goal == Goal::SelectUia
                    || !proposals::proposable(goal)
                    || args.expect_proposal.is_none()
                    || args.definition.is_some()
            })
            || (args.share_steps && args.goal != Goal::Handoff)
            || args.device.is_some() != self.device
            || args.instance.is_some() != self.instance
            || args.source_receipt.is_some() != self.source
            || args.project.is_some() != self.project
            || args.space.is_some() != self.space
            || self
                .server
                .is_some_and(|server| args.server.is_some() != server)
        {
            return Err(BAD_ARGS.into());
        }
        Ok(())
    }
}

pub(super) type Effect<'a> = Pin<Box<dyn Future<Output = Result<Evidence, String>> + 'a>>;
pub(super) type Proof<'a> = Pin<Box<dyn Future<Output = Result<ContentDigest, String>> + 'a>>;

/// An interrupted effect which only a separately approved read can settle.
/// `flag` names the write which this read never performs.
pub(super) struct Readback {
    pub(super) domain: &'static str,
    pub(super) operation: &'static str,
    pub(super) flag: &'static str,
}

/// Everything that differs between the reviewed operations. Confirmation,
/// journal, locking and output stay in the shared flow and cannot be
/// changed by a step.
pub(super) trait StepAdapter: Sync {
    /// Which identifiers belong to the goal.
    fn validate(&self, args: &PlanArgs) -> Result<(), String>;

    /// Local and read-only. The preview is what the operator reviews.
    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        issued: i64,
    ) -> Result<Change, String>;

    /// Runs once per admitted receipt, under the journal lock.
    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a>;

    /// Independent local read of a finished effect. None leaves it unknown.
    fn reconcile(
        &self,
        _site: &Site,
        _root: &File,
        _args: &PlanArgs,
        _receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(None)
    }

    /// The settled outcomes a receipt of this step may claim.
    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool;

    /// Bound to a live device proof.
    fn needs_proof(&self) -> bool {
        false
    }

    /// The live proof the second approval is bound to. Read-only.
    fn proof<'a>(
        &'a self,
        _site: &'a Site,
        _args: &'a PlanArgs,
        _review: &'a Review,
        _deadline: i64,
    ) -> Proof<'a> {
        Box::pin(std::future::ready(Err(CHANGED.to_owned())))
    }

    /// Set where an unknown outcome needs `read_back` instead of `reconcile`.
    fn readback(&self) -> Option<Readback> {
        None
    }

    /// Reads the outcome of an interrupted effect. Never repeats it.
    fn read_back<'a>(
        &'a self,
        _site: &'a Site,
        _args: &'a PlanArgs,
        _review: &'a Review,
        _proof: ContentDigest,
        _deadline: i64,
    ) -> Effect<'a> {
        Box::pin(std::future::ready(Err(CHANGED.to_owned())))
    }

    /// The native command where this host cannot carry out the step.
    fn unsupported(&self) -> Option<&'static str> {
        None
    }

    /// Whether the identifiers of the step can be read back locally.
    fn local_identifiers(&self) -> bool {
        !self.needs_proof()
    }

    /// The evidence came from an endpoint and cannot be read back locally.
    fn probes(&self) -> bool {
        false
    }

    /// An unknown outcome does not prevent a new attempt in a new plan,
    /// because the effect is read-only or fully observable.
    fn repeatable(&self) -> bool {
        false
    }

    /// The operator chooses the target when no valid one is configured.
    fn operator_input(&self) -> bool {
        false
    }

    /// The request which the current local state stands for.
    fn local_request(&self, goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(Some(PlanArgs::new(goal)))
    }

    /// Whether settled evidence still counts for the progress of a plan.
    fn still_current(&self, site: &Site, root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        self.reconcile(site, root, args, receipt)
            .is_ok_and(|evidence| evidence.is_some())
    }
}

pub(super) fn adapter(goal: Goal) -> &'static dyn StepAdapter {
    static SELECT_MODEL: SelectionStep = SelectionStep {
        identifiers: Identifiers {
            model: true,
            ..NO_IDENTIFIERS
        },
        selected: Evidence::ProfileModelSelected,
    };
    static SELECT_UIA: SelectionStep = SelectionStep {
        identifiers: Identifiers {
            definition: Some(true),
            ..NO_IDENTIFIERS
        },
        selected: Evidence::ProfileUiaSelected,
    };
    static CHECK_DEVICE: DeviceStep = DeviceStep {
        identifiers: Identifiers {
            device: true,
            instance: true,
            ..NO_IDENTIFIERS
        },
        verified: Evidence::DeviceAuthorized,
    };
    static HANDOFF: DeviceStep = DeviceStep {
        identifiers: Identifiers {
            definition: None,
            device: true,
            instance: true,
            source: true,
            ..NO_IDENTIFIERS
        },
        verified: Evidence::SetupNoteSaved,
    };
    match goal {
        Goal::Bootstrap => &BootstrapStep,
        Goal::ProtectHome => &ProtectHomeStep,
        Goal::SelectModel => &SELECT_MODEL,
        Goal::SelectUia => &SELECT_UIA,
        Goal::RestoreSelection => &RestoreStep,
        Goal::CheckProvider => &ProviderStep,
        Goal::CheckGateway => &GatewayStep,
        Goal::CheckDevice => &CHECK_DEVICE,
        Goal::Handoff => &HANDOFF,
        Goal::GatewayService => &steps::service::GatewayServiceStep,
        Goal::OnionIdentity => &steps::identity::OnionIdentityStep,
        Goal::EnrollDevice => &steps::devices::EnrollDeviceStep,
        Goal::DeviceMembership => &steps::devices::DeviceMembershipStep,
        Goal::ProvisionAssistant => &steps::assistant::ProvisionAssistantStep,
        Goal::MemorySpace => &steps::memory::MemorySpaceStep,
        Goal::TrustProject => &steps::project::TrustProjectStep,
        Goal::ToolsMcp => &steps::tools::ToolsMcpStep,
        Goal::WebAccess => &steps::web::WebAccessStep,
    }
}

// Every step after the bootstrap works on an existing private home.
pub(super) fn private_home(root: Option<&File>) -> Result<&File, String> {
    let root = root.ok_or("Zuerst das lokale Home mit harw setup plan einrichten.")?;
    private(root)?;
    Ok(root)
}

// The selection stored in the profile, if it is one a step would accept.
fn configured(goal: Goal, site: &Site, root: &File) -> LocalRequest {
    let settings = site.resolve(&site.document(root)?)?.harness;
    let mut args = PlanArgs::new(goal);
    if goal == Goal::SelectUia {
        args.definition = settings.active_uia_definition;
    } else {
        args.provider = settings.default_provider;
        args.model = settings.default_model;
    }
    Ok(args.validate().is_ok().then_some(args))
}

struct BootstrapStep;

impl StepAdapter for BootstrapStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        bootstrap::prepare(site, root)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        _args: &'a PlanArgs,
        journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(create_home(site, journal, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        _args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(bootstrap::verified(site, root)
            .ok()
            .filter(|_| {
                receipt.installation.is_some()
                    && site.installation(root).ok() == receipt.installation
            })
            .map(|_| Evidence::BootstrapReady))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        (phase, evidence) == (Phase::Verified, Evidence::BootstrapReady)
    }
}

async fn create_home(
    site: &Site,
    journal: &Journal<'_>,
    receipt: &mut Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    if !receipt.review.satisfied {
        bootstrap::apply(site, journal, receipt, deadline)?;
    }
    bootstrap::verified(site, &journal.root)?;
    receipt.installation = Some(site.installation(&journal.root)?);
    Ok(Evidence::BootstrapReady)
}

struct ProtectHomeStep;

impl StepAdapter for ProtectHomeStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        let root = root.ok_or(STORAGE)?;
        let mode = root.metadata().map_err(|_| STORAGE)?.mode() & 0o7777;
        if mode & 0o7700 != 0o700 {
            return Err("Diese Rechte müssen am Ziel manuell geprüft werden.".into());
        }
        Ok(Change {
            before: digest(&(site.scope, mode))?,
            after: Some(digest(&(site.scope, 0o700u32))?),
            satisfied: mode == 0o700,
            preview: json!({"operation":"restrict_home_only", "from":format!("{mode:04o}"), "to":"0700", "recursive":false}),
        })
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(restrict_home(
            site,
            args,
            journal,
            &receipt.review,
            deadline,
        ))
    }

    fn reconcile(
        &self,
        _site: &Site,
        root: &File,
        _args: &PlanArgs,
        _receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(private(root).ok().map(|()| Evidence::HomePrivate))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        (phase, evidence) == (Phase::Verified, Evidence::HomePrivate)
    }

    fn repeatable(&self) -> bool {
        true
    }
}

async fn restrict_home(
    site: &Site,
    args: &PlanArgs,
    journal: &Journal<'_>,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    exact(site, args, review, deadline)?;
    if !review.satisfied {
        journal
            .root
            .set_permissions(std::fs::Permissions::from_mode(0o700))
            .map_err(|_| STORAGE)?;
        journal.root.sync_all().map_err(|_| STORAGE)?;
    }
    private(&journal.root)?;
    Ok(Evidence::HomePrivate)
}

struct SelectionStep {
    identifiers: Identifiers,
    selected: Evidence,
}

impl StepAdapter for SelectionStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        self.identifiers.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        selection::prepare(site, private_home(root)?, args)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(select(site, args, journal, &receipt.review, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(selection::verified(site, root, args, &receipt.review).ok())
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        (phase, evidence) == (Phase::Verified, self.selected)
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn operator_input(&self) -> bool {
        true
    }

    fn local_request(&self, goal: Goal, site: &Site, root: &File) -> LocalRequest {
        configured(goal, site, root)
    }

    // Another selection of the same plan changes the whole file. For the
    // plan it is enough that this exact selection is still in effect.
    fn still_current(&self, site: &Site, root: &File, args: &PlanArgs, _receipt: &Receipt) -> bool {
        selection::prepare(site, root, args).is_ok_and(|change| change.satisfied)
    }
}

async fn select(
    site: &Site,
    args: &PlanArgs,
    journal: &Journal<'_>,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    selection::apply(site, &journal.root, args, review, deadline)
}

struct RestoreStep;

impl StepAdapter for RestoreStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            source: true,
            ..NO_IDENTIFIERS
        }
        .check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        selection::restore::prepare(site, private_home(root)?, args)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(restore(site, args, journal, &receipt.review, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        Ok(selection::restore::verified(site, root, args, &receipt.review).ok())
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        (phase, evidence) == (Phase::Verified, Evidence::SelectionRestored)
    }
}

async fn restore(
    site: &Site,
    args: &PlanArgs,
    journal: &Journal<'_>,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    selection::restore::apply(site, &journal.root, args, review, deadline)
}

struct ProviderStep;

impl StepAdapter for ProviderStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            model: true,
            ..NO_IDENTIFIERS
        }
        .check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        selection::prepare(site, private_home(root)?, args)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(probe::provider(site, args, &receipt.review, deadline))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        match phase {
            Phase::Admitted => false,
            Phase::Verified => evidence == Evidence::ModelListed,
            Phase::Blocked => matches!(
                evidence,
                Evidence::ModelMissing
                    | Evidence::CatalogIncomplete
                    | Evidence::CredentialUnavailable
                    | Evidence::CredentialRejected
                    | Evidence::EndpointUnavailable
                    | Evidence::InvalidResponse
            ),
        }
    }

    fn probes(&self) -> bool {
        true
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn local_request(&self, goal: Goal, site: &Site, root: &File) -> LocalRequest {
        configured(goal, site, root)
    }

    fn still_current(&self, site: &Site, _root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        unchanged(site, args, &receipt.review)
    }
}

struct GatewayStep;

impl StepAdapter for GatewayStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        probe::gateway_plan(site, private_home(root)?)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(probe::gateway(site, args, &receipt.review, deadline))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        match phase {
            Phase::Admitted => false,
            Phase::Verified => evidence == Evidence::LocalSessionHello,
            Phase::Blocked => matches!(
                evidence,
                Evidence::EndpointUnavailable | Evidence::InvalidResponse
            ),
        }
    }

    fn probes(&self) -> bool {
        true
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn still_current(&self, site: &Site, _root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        unchanged(site, args, &receipt.review)
    }
}

struct DeviceStep {
    identifiers: Identifiers,
    verified: Evidence,
}

impl StepAdapter for DeviceStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        self.identifiers.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        issued: i64,
    ) -> Result<Change, String> {
        personal::prepare(site, private_home(root)?, args, issued)
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(reach_device(site, args, receipt, deadline))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        (phase, evidence) == (Phase::Verified, self.verified)
    }

    fn needs_proof(&self) -> bool {
        true
    }

    fn proof<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        review: &'a Review,
        deadline: i64,
    ) -> Proof<'a> {
        Box::pin(personal::proof(site, args, review, deadline))
    }

    fn readback(&self) -> Option<Readback> {
        (self.verified == Evidence::SetupNoteSaved).then_some(Readback {
            domain: "harw.setup.reconcile-handoff/v1",
            operation: "read_existing_handoff_only",
            flag: "writes_notebook",
        })
    }

    fn read_back<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        review: &'a Review,
        proof: ContentDigest,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(read_note(site, args, review, proof, deadline))
    }

    fn probes(&self) -> bool {
        true
    }

    // Reading a permission may be repeated, publishing a note may not.
    fn repeatable(&self) -> bool {
        self.verified == Evidence::DeviceAuthorized
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }

    fn still_current(&self, site: &Site, _root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        unchanged(site, args, &receipt.review)
    }
}

async fn reach_device(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    let proof = receipt.proof.ok_or(CHANGED)?;
    personal::apply(site, args, &receipt.review, proof, deadline).await
}

async fn read_note(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
    proof: ContentDigest,
    deadline: i64,
) -> Result<Evidence, String> {
    personal::readback(site, args, review, proof, deadline).await?;
    Ok(Evidence::SetupNoteSaved)
}

pub(super) fn prepare(
    site: &Site,
    args: &PlanArgs,
    issued: i64,
    nonce: ContentDigest,
) -> Result<(Review, Value), String> {
    args.validate()?;
    let root = site.root()?;
    let change = match args.expect_proposal {
        // A handoff compares the proposal it shares, not its own step.
        Some(expected) if args.goal != Goal::Handoff => {
            let root = root.as_ref().ok_or(STORAGE)?;
            proposals::matched(site, root, args, issued, expected)?.0
        }
        _ => adapter(args.goal).prepare(site, root.as_ref(), args, issued)?,
    };
    Ok((
        Review {
            version: 1,
            nonce,
            issued,
            scope: site.scope,
            goal: args.goal,
            request: digest(args)?,
            expected: args.expect_proposal,
            root: root.as_ref().map(Identity::read).transpose()?,
            before: change.before,
            after: change.after,
            satisfied: change.satisfied,
            plan: None,
        },
        change.preview,
    ))
}

/// Prepare the same review afresh. The plan it belongs to is part of its
/// identity but says nothing about the target, so it is carried over.
pub(super) fn again(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
) -> Result<(Review, Value), String> {
    let (mut fresh, preview) = prepare(site, args, review.issued, review.nonce)?;
    fresh.plan = review.plan;
    Ok((fresh, preview))
}

pub(super) fn unchanged(site: &Site, args: &PlanArgs, review: &Review) -> bool {
    again(site, args, review).is_ok_and(|(fresh, _)| fresh == *review)
}

pub(super) fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn parse(token: &str) -> Result<(i64, ContentDigest), String> {
    let (issued, id) = token.split_once('.').ok_or(CHANGED)?;
    let issued: i64 = issued.parse().map_err(|_| CHANGED)?;
    let id: ContentDigest = id.parse().map_err(|_| CHANGED)?;
    if issued < 0 || issued > now() || token != format!("{issued}.{id}") {
        return Err(CHANGED.into());
    }
    Ok((issued, id))
}

fn challenge(
    plan: ContentDigest,
    target: Option<ContentDigest>,
    issued: i64,
) -> Result<String, String> {
    let id = digest(&(
        "harw.setup.operator.effect/v1",
        plan,
        target,
        issued,
        APPROVAL_TTL,
    ))?;
    Ok(match target {
        Some(proof) => format!("{proof}.{issued}.{id}"),
        None => format!("{issued}.{id}"),
    })
}

// Validate the second approval before resolving a credential or opening
// AuthHub. The bound proof will be compared again under the live grant.
fn approved_effect(
    id: ContentDigest,
    token: &str,
    needs_device: bool,
    earliest: i64,
) -> Result<(Option<ContentDigest>, i64), String> {
    let (proof, timed) = if needs_device {
        let (proof, timed) = token.split_once('.').ok_or(CHANGED)?;
        (
            Some(proof.parse::<ContentDigest>().map_err(|_| CHANGED)?),
            timed,
        )
    } else {
        (None, token)
    };
    let (second, _) = parse(timed)?;
    if second < earliest || challenge(id, proof, second)? != token {
        return Err(CHANGED.into());
    }
    let expires = second.saturating_add(APPROVAL_TTL);
    live(expires)?;
    Ok((proof, expires))
}

pub(super) fn live(deadline: i64) -> Result<(), String> {
    if now() >= deadline {
        return Err("Freigabe abgelaufen. Einrichtung erneut prüfen.".into());
    }
    Ok(())
}

pub(super) fn exact(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
    deadline: i64,
) -> Result<(), String> {
    if again(site, args, review)?.0 != *review {
        return Err(CHANGED.into());
    }
    site.fence(review.root.ok_or(CHANGED)?)?;
    live(deadline)
}

pub(super) async fn run(home: &Path, action: SetupAction) -> Result<Value, String> {
    let site = Site::open(home)?;
    match action {
        SetupAction::Plan(PlanCommand {
            request: args,
            in_plan,
        }) => {
            args.validate()?;
            let plan = if in_plan {
                let plan = plan_store::read(&site)?.ok_or(plan_store::MISSING)?;
                admit(&site, &plan, &args, false)?;
                Some(plan.id)
            } else {
                None
            };
            if let Some(native) = adapter(args.goal).unsupported() {
                return Ok(json!({
                    "version":1, "state":"unsupported", "goal":args.goal,
                    "native_command":native, "writes":false,
                }));
            }
            let (mut review, preview) = prepare(&site, &args, now(), random()?)?;
            // An expired proposal starts nothing. Reading a finished receipt
            // again still works, so the comparison itself has no clock.
            live(review.deadline())?;
            review.plan = plan;
            let mut result = json!({
                "version":1, "state":"awaiting_confirmation", "goal":review.goal,
                "target":site.scope, "profile":site.profile_name, "platform":std::env::consts::OS,
                "architecture":std::env::consts::ARCH, "release":env!("CARGO_PKG_VERSION"),
                "owner":"local_operator", "review":preview, "revision":review.before,
                "already_satisfied":review.satisfied, "requires_effect_approval":review.sensitive(),
                "expires_at_unix":review.deadline(), "confirm":review.confirm()?,
                "receipt_id":review.id()?, "next":"repeat_goal_and_ids_with_setup_resume_and_confirm",
                "model_invocations":0, "automatic_repairs":false, "writes":false,
            });
            if let Some(id) = review.plan {
                result["setup_plan"] = json!(id);
            }
            Ok(result)
        }
        SetupAction::Resume(resume) => resume_plan(&site, resume).await,
        SetupAction::Verify(verify) => {
            verify.request.validate()?;
            if let Some(id) = verify.receipt {
                let receipt =
                    Journal::read(&site, id)?.ok_or("Einrichtungsbeleg nicht gefunden.")?;
                receipt.review.binds(&site, &verify.request)?;
                return project(&site, &verify.request, &receipt, true);
            }
            if verify.request.goal != Goal::Bootstrap {
                return Err(
                    "Für diesen Schritt den ursprünglichen Beleg mit --receipt angeben.".into(),
                );
            }
            let root = site.require_root()?;
            bootstrap::verified(&site, &root)?;
            Ok(
                json!({"version":1,"state":"verified","target":site.scope,"evidence":Evidence::BootstrapReady,
                "observed_at_unix":now(),"live_provider_checked":false,"live_gateway_checked":false}),
            )
        }
        SetupAction::Start {
            topology: Some(StartTarget::Plan(topology)),
        } => {
            plan_store::start(&site, topology)?;
            report(&site)
        }
        #[cfg(all(target_os = "linux", feature = "onion"))]
        SetupAction::Start {
            topology: Some(StartTarget::ExistingServer),
        } => Ok(json!({
            "version":1, "state":"existing_server", "command":graph::JOIN_COMMAND,
            "plan_created":false, "writes":false,
        })),
        SetupAction::Start { topology: None } => Ok(start_choices()),
        SetupAction::Progress { .. } => report(&site),
        SetupAction::Next => next(&site),
        SetupAction::Skip { step } => {
            plan_store::skip(&site, step)?;
            report(&site)
        }
        SetupAction::Unskip { step } => {
            plan_store::unskip(&site, step)?;
            report(&site)
        }
        SetupAction::Cancel => {
            plan_store::cancel(&site)?;
            report(&site)
        }
        SetupAction::Proposals => proposals::list(&site),
        // Both are handled before this runtime exists.
        SetupAction::Status | SetupAction::HelpChat => Err(BAD_ARGS.into()),
    }
}

pub(super) fn random() -> Result<ContentDigest, String> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| STORAGE)?;
    Ok(ContentDigest::of(&random))
}

fn report(site: &Site) -> Result<Value, String> {
    serde_json::to_value(progress(site)?)
        .map_err(|_| "Einrichtungsstand konnte nicht ausgegeben werden.".into())
}

/// Reconstructed from the plan, its receipts and local reads only.
pub(super) fn progress(site: &Site) -> Result<Progress, String> {
    match plan_store::read(site)? {
        Some(plan) => observe(site, &plan, false),
        None => Ok(Progress::not_started(now())),
    }
}

/// `holds_lock` is set when this process already owns the journal lock,
/// which says nothing about another running step.
pub(super) fn observe(site: &Site, plan: &SetupPlan, holds_lock: bool) -> Result<Progress, String> {
    let root = site.require_root()?;
    let mut steps = BTreeMap::new();
    let mut receipts = BTreeMap::new();
    let mut admitted = false;
    for step in plan.topology.steps() {
        let adapter = adapter(step.goal);
        let request = adapter.local_request(step.goal, site, &root);
        if step.platform.supported() {
            steps.insert(step.id, observation(site, adapter, &request));
        }
        let Some(id) = plan.receipts.get(&step.id) else {
            continue;
        };
        // An unreadable, foreign or missing receipt is never evidence.
        let receipt = Journal::read(site, *id).ok().flatten().filter(|receipt| {
            receipt.review.goal == step.goal && receipt.review.plan == Some(plan.id)
        });
        admitted |= receipt
            .as_ref()
            .is_some_and(|receipt| receipt.phase == Phase::Admitted);
        receipts.insert(
            step.id,
            receipt.map(|receipt| Recorded {
                phase: receipt.phase,
                evidence: receipt.evidence,
                observed: receipt.observed,
                current: current(site, &root, adapter, &request, &receipt),
            }),
        );
    }
    let running = admitted
        && !holds_lock
        && match Journal::observe(site, plan.id)? {
            Some(journal) => journal.busy()?,
            None => false,
        };
    Ok(graph::project(
        plan,
        &receipts,
        &Observations {
            observed: now(),
            scope_matches: plan.scope == site.scope,
            running,
            steps,
        },
    ))
}

/// The request which the local configuration stands for. None when only
/// the operator knows the identifiers.
pub(super) type LocalRequest = Result<Option<PlanArgs>, String>;

fn observation(site: &Site, adapter: &dyn StepAdapter, request: &LocalRequest) -> Observation {
    if adapter.unsupported().is_some() {
        return Observation::Unsupported;
    }
    let args = match request {
        Ok(Some(args)) => args,
        Ok(None) => return Observation::NeedsInput,
        Err(_) => return Observation::Unavailable,
    };
    // This review is never shown or stored. It needs no unique nonce.
    match prepare(site, args, now(), ContentDigest::of(b"local observation")) {
        Ok((review, _)) if review.satisfied => Observation::Satisfied,
        Ok((review, _)) => Observation::Prepared {
            sensitive: review.sensitive(),
        },
        Err(_) if adapter.operator_input() => Observation::NeedsInput,
        Err(_) => Observation::Unavailable,
    }
}

fn current(
    site: &Site,
    root: &File,
    adapter: &dyn StepAdapter,
    request: &LocalRequest,
    receipt: &Receipt,
) -> Option<bool> {
    let args = match request {
        Ok(Some(args)) => args,
        // These identifiers are not stored locally and cannot be compared.
        Ok(None) if !adapter.local_identifiers() => return None,
        _ => return Some(false),
    };
    if digest(args).ok() != Some(receipt.review.request) {
        return Some(false);
    }
    // The key of the original request is not part of its identity. Without
    // it a probe which came from a proposal would look like drift.
    let args = &PlanArgs {
        expect_proposal: receipt.review.expected,
        ..args.clone()
    };
    Some(match receipt.phase {
        Phase::Admitted => adapter
            .reconcile(site, root, args, receipt)
            .is_ok_and(|evidence| evidence.is_some()),
        // There is no effect to read back, only the reviewed state.
        Phase::Blocked if receipt.evidence == Evidence::NotApplied => {
            unchanged(site, args, &receipt.review)
        }
        Phase::Verified | Phase::Blocked => adapter.still_current(site, root, args, receipt),
    })
}

/// Whether the plan is open for this step now. This grants nothing. Both
/// confirmations of the step itself are still required.
fn admit(site: &Site, plan: &SetupPlan, args: &PlanArgs, holds_lock: bool) -> Result<(), String> {
    plan.open(site)?;
    let step = plan.topology.step_for(args.goal).ok_or(NOT_IN_PLAN)?;
    let state = observe(site, plan, holds_lock)?
        .step(step.id)
        .map(|step| step.state);
    if !matches!(
        state,
        Some(
            StepState::AwaitingInput
                | StepState::AwaitingApproval
                | StepState::Ready
                | StepState::Failed
                | StepState::Verified
        )
    ) {
        return Err(STEP_CLOSED.into());
    }
    let adapter = adapter(args.goal);
    if adapter.probes()
        && let Some(local) = adapter.local_request(args.goal, site, &site.require_root()?)?
        && digest(&local)? != digest(args)?
    {
        return Err(OTHER_SELECTION.into());
    }
    Ok(())
}

/// Every way to begin, each with its own command. Nothing is started.
fn start_choices() -> Value {
    let choices: Vec<Value> = StartTarget::value_variants()
        .iter()
        .filter_map(|target| {
            let value = target.to_possible_value()?;
            let name = value.get_name();
            let command = match target {
                StartTarget::Plan(_) => format!("harw setup start --topology {name}"),
                #[cfg(all(target_os = "linux", feature = "onion"))]
                StartTarget::ExistingServer => graph::JOIN_COMMAND.to_owned(),
            };
            Some(json!({"topology":name, "command":command}))
        })
        .collect();
    json!({"version":1, "state":"choose_start", "writes":false, "choices":choices})
}

/// One suggestion for the operator. The confirmation of an unsettled step
/// is repeated here only, because a lost terminal would otherwise strand it.
fn next(site: &Site) -> Result<Value, String> {
    const START: &str = "harw setup start --topology TOPOLOGY";
    let progress = progress(site)?;
    let step = progress.next.and_then(|id| progress.step(id));
    let mut confirm = None;
    let (action, command) = match (progress.state, step) {
        (_, Some(step)) if step.state.in_flight() => {
            let receipt = step
                .receipt_id
                .and_then(|id| Journal::read(site, id).ok().flatten())
                .filter(|receipt| receipt.phase == Phase::Admitted);
            match receipt {
                Some(receipt) => {
                    confirm = Some(receipt.review.confirm()?);
                    (
                        "reconcile_original_receipt",
                        Some(command("resume", &progress, step.id, " --confirm PLAN")),
                    )
                }
                None if progress.state == PlanState::Cancelled => {
                    ("start_plan", Some(START.to_owned()))
                }
                None => (
                    "cancel_and_start_new_plan",
                    Some("harw setup cancel".to_owned()),
                ),
            }
        }
        (_, Some(step)) if step.state == StepState::Blocked => (
            "resolve_locally_then_check_again",
            Some("harw setup progress".to_owned()),
        ),
        (_, Some(step)) => (
            "plan_step",
            Some(command("plan --in-plan", &progress, step.id, "")),
        ),
        (PlanState::NotStarted | PlanState::Cancelled, None) => {
            ("start_plan", Some(START.to_owned()))
        }
        (PlanState::Stale, None) => (
            "cancel_and_start_new_plan",
            Some("harw setup cancel".to_owned()),
        ),
        (PlanState::Complete, None) => ("setup_complete", None),
        (PlanState::Active, None) => ("none", None),
    };
    let mut result = json!({
        "version":1, "state":progress.state, "step":step, "action":action,
        "command":command, "confirm":confirm,
    });
    #[cfg(all(target_os = "linux", feature = "onion"))]
    {
        if action == "start_plan" {
            result["existing_server_command"] = json!(graph::JOIN_COMMAND);
        }
    }
    // The device check only reads. The model and the send grant that it needs
    // come from these two commands.
    let check = graph::StepId::CheckDevice;
    let missing = match step {
        Some(step) => step.id == check,
        None => {
            progress.state == PlanState::Active
                && progress.step(check).is_some_and(|step| {
                    !matches!(step.state, StepState::Verified | StepState::Skipped)
                })
        }
    };
    if missing {
        result["commands"] = json!([MODEL_COMMAND, GRANT_COMMAND]);
    }
    Ok(result)
}

// Identifiers appear as placeholders. The plan does not know them.
fn command(verb: &str, progress: &Progress, id: graph::StepId, suffix: &str) -> String {
    let inputs = progress
        .topology
        .into_iter()
        .flat_map(graph::Topology::steps)
        .find(|step| step.id == id)
        .map(|step| step.inputs)
        .filter(|inputs| !inputs.is_empty())
        .map(|inputs| format!(" {inputs}"))
        .unwrap_or_default();
    format!("harw setup {verb} --step {}{inputs}{suffix}", id.name())
}

async fn resume_plan(site: &Site, resume: ResumeArgs) -> Result<Value, String> {
    let args = &resume.request;
    args.validate()?;
    let (nonce, token) = resume.confirm.split_once('.').ok_or(CHANGED)?;
    let nonce: ContentDigest = nonce.parse().map_err(|_| CHANGED)?;
    let (issued, id) = parse(token)?;
    let prior = Journal::read(site, id)?;
    let (review, preview) = if let Some(receipt) = &prior {
        receipt.review.binds(site, args)?;
        if receipt.review.confirm()? != resume.confirm {
            return Err(CHANGED.into());
        }
        plan_store::rejoin(site, &receipt.review, id)?;
        if receipt.phase != Phase::Admitted {
            return project(site, args, receipt, true);
        }
        // A completed local write can be reconciled by an independent read.
        // Where that read needs a live membership lookup, it requires its
        // own fresh read-only approval. Never repeat an interrupted request.
        if let Some(readback) = adapter(args.goal).readback() {
            let proof = receipt.proof.ok_or(CHANGED)?;
            let check = digest(&(readback.domain, id, proof))?;
            let Some(token) = resume.approve_effect.as_deref() else {
                let second = now();
                let (fresh, preview) = again(site, args, &receipt.review)?;
                if receipt.review != fresh {
                    return Err(CHANGED.into());
                }
                return Ok(json!({
                    "version":1,"state":"awaiting_effect_approval","goal":args.goal,
                    "target":site.scope,"receipt_id":id,"original_review":preview,
                    "operation":readback.operation,(readback.flag):false,
                    "endpoint_proof":proof,"approve_effect":challenge(check,Some(proof),second)?,
                    "expires_at_unix":second+APPROVAL_TTL,
                    "next":"repeat_resume_with_confirm_and_approve_effect"
                }));
            };
            let (approved, until) = approved_effect(check, token, true, receipt.observed)?;
            if approved != Some(proof) {
                return Err(CHANGED.into());
            }
            let journal = Journal::lock(site, site.require_root()?, id)?;
            let mut current = journal.current()?.ok_or(CHANGED)?;
            if current.phase != Phase::Admitted {
                return project(site, args, &current, true);
            }
            if current.proof != Some(proof) || current.review != receipt.review {
                return Err(CHANGED.into());
            }
            let evidence = adapter(args.goal)
                .read_back(site, args, &current.review, proof, until)
                .await?;
            current.finish(evidence);
            journal.save(&current)?;
            return project(site, args, &current, true);
        }
        if args.goal != Goal::Bootstrap {
            if let Some(evidence) = reconcile(site, args, receipt)? {
                let journal = Journal::lock(site, site.require_root()?, id)?;
                let mut current = journal.current()?.ok_or(CHANGED)?;
                current.finish(evidence);
                journal.save(&current)?;
                return project(site, args, &current, true);
            }
            return project(site, args, receipt, true);
        }
        (receipt.review.clone(), Value::Null)
    } else {
        let (mut review, preview) = prepare(site, args, issued, nonce)?;
        if review.id()? != id {
            // A token from another or no plan matches neither identity. It
            // never falls back to a single step outside the plan.
            review.plan = plan_store::read(site)?.map(|plan| plan.id);
        }
        (review, preview)
    };
    if review.id()? != id || review.confirm()? != resume.confirm {
        return Err(CHANGED.into());
    }
    if prior.is_none()
        && let Some(bound) = review.plan
    {
        let plan = plan_store::read(site)?
            .filter(|plan| plan.id == bound)
            .ok_or(CHANGED)?;
        admit(site, &plan, args, false)?;
    }
    let mut deadline = review.deadline();
    // Interrupted bootstrap has an existing immutable intent. A stale
    // original receipt permits a recovery preview only. Require a fresh
    // exact approval before publishing any remaining part of that image.
    let recovery = prior.is_some() && args.goal == Goal::Bootstrap && now() >= deadline;
    if recovery {
        deadline = now().saturating_add(APPROVAL_TTL);
    }
    live(deadline)?;
    let needs_device = adapter(args.goal).needs_proof();
    let proof = if review.sensitive() || recovery {
        let Some(token) = resume.approve_effect.as_deref() else {
            // The first confirmation permits one local proof lookup only.
            let proof = if needs_device {
                exact(site, args, &review, deadline)?;
                Some(
                    adapter(args.goal)
                        .proof(site, args, &review, deadline)
                        .await?,
                )
            } else {
                None
            };
            let second = now();
            live(deadline)?;
            return Ok(json!({
                "version":1,"state":"awaiting_effect_approval","goal":review.goal,
                "target":site.scope,"review":preview,"receipt_id":id,"endpoint_proof":proof,
                "resume_original_bootstrap":recovery,
                "approve_effect":challenge(id,proof,second)?,
                "expires_at_unix":deadline.min(second+APPROVAL_TTL),
                "next":"repeat_resume_with_confirm_and_approve_effect"
            }));
        };
        let earliest = if recovery {
            issued.saturating_add(PLAN_TTL)
        } else {
            issued
        };
        let (proof, expiry) = approved_effect(id, token, needs_device, earliest)?;
        deadline = deadline.min(expiry);
        proof
    } else if resume.approve_effect.is_some() {
        return Err(CHANGED.into());
    } else {
        None
    };
    live(deadline)?;
    let root = match review.root {
        Some(_) => site.require_root()?,
        None if prior.is_some() => site.require_root()?,
        None if args.goal == Goal::Bootstrap => site.create_root()?,
        None => return Err(CHANGED.into()),
    };
    let observed = Identity::read(&root)?;
    if review.root.is_some_and(|expected| expected != observed) {
        return Err(CHANGED.into());
    }
    site.fence(observed)?;
    let journal = Journal::lock(site, root, id)?;
    let mut receipt = match (journal.current()?, prior) {
        (Some(existing), Some(_)) if existing.phase == Phase::Admitted => existing,
        (Some(existing), _) => return project(site, args, &existing, true),
        (None, None) => {
            live(deadline)?;
            if let Some(bound) = review.plan {
                let plan = plan_store::load(&journal)?
                    .filter(|plan| plan.id == bound)
                    .ok_or(CHANGED)?;
                admit(site, &plan, args, true)?;
            }
            if args.goal != Goal::Bootstrap {
                exact(site, args, &review, deadline)?;
            } else {
                bootstrap::ensure_target(site, &journal.root, &review)?;
            }
            let receipt = Receipt::new(review, observed, proof);
            journal.save(&receipt)?;
            // The plan must know the intent before the effect can start.
            plan_store::record(&journal, &receipt.review, id)?;
            receipt
        }
        (None, Some(_)) => return Err(CHANGED.into()),
    };
    let result = execute(site, args, &journal, &mut receipt, deadline).await;
    match result {
        Ok(evidence) => receipt.finish(evidence),
        Err(error) if args.goal == Goal::Bootstrap => return Err(error),
        // A failed post-check may follow a committed change. Keep the
        // original intent so a later resume can reconcile, never replay.
        Err(_) => return project(site, args, &receipt, false),
    }
    journal.save(&receipt)?;
    project(site, args, &receipt, false)
}

async fn execute(
    site: &Site,
    args: &PlanArgs,
    journal: &Journal<'_>,
    receipt: &mut Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    site.fence(receipt.root)?;
    live(deadline)?;
    adapter(args.goal)
        .execute(site, args, journal, receipt, deadline)
        .await
}

fn reconcile(site: &Site, args: &PlanArgs, receipt: &Receipt) -> Result<Option<Evidence>, String> {
    let root = site.require_root()?;
    site.fence(receipt.root)?;
    adapter(args.goal).reconcile(site, &root, args, receipt)
}

fn project(site: &Site, args: &PlanArgs, receipt: &Receipt, replay: bool) -> Result<Value, String> {
    receipt.review.binds(site, args)?;
    site.fence(receipt.root)?;
    let live_effect = adapter(args.goal).probes();
    let observed = if live_effect || receipt.evidence == Evidence::NotApplied {
        unchanged(site, args, &receipt.review)
    } else {
        reconcile(site, args, receipt)?.is_some()
    };
    let state = match (receipt.phase, observed) {
        (Phase::Admitted, _) => "uncertain",
        (_, false) => "drift",
        (Phase::Verified, true) => "verified",
        (Phase::Blocked, true) => "blocked",
    };
    let mut result = json!({
        "version":1, "state":state, "goal":receipt.review.goal, "receipt_id":receipt.review.id()?,
        "target":site.scope, "observed_at_unix":receipt.observed, "evidence":receipt.evidence,
        "verified_at_endpoint":matches!(args.goal, Goal::CheckProvider | Goal::CheckGateway | Goal::CheckDevice)
            && receipt.phase == Phase::Verified,
        "local_state_matches":observed,
        "replayed":replay, "already_satisfied":receipt.review.satisfied,
        "endpoint_repeated":false, "historical_probe":replay && live_effect,
        "next":if state=="drift" {"review_current_state_and_replan"} else {receipt.evidence.next()},
    });
    if state != "drift" && receipt.evidence == Evidence::AssistantProvisioned {
        result["commands"] = json!([MODEL_COMMAND, GRANT_COMMAND]);
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
