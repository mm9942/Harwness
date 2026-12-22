//! Operator commands only. Admission and evidence are separate. A plan is
//! stateless until its exact local confirmation, including any required
//! endpoint approval. No operation here is registered as a model tool.

use std::{os::unix::fs::MetadataExt as _, path::Path};

use clap::{Args, ValueEnum};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::SetupAction;

use super::{
    bootstrap,
    journal::{Journal, Phase, Receipt},
    local::{CHANGED, Identity, STORAGE, Site, digest, private},
    personal, probe, selection,
};

pub(super) const PLAN_TTL: i64 = 10 * 60;
const APPROVAL_TTL: i64 = 90;
const BAD_ARGS: &str = "Nur die zum gewählten Einrichtungsziel gehörenden Kennungen angeben. Keine Schlüssel oder URLs verwenden.";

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
    /// Kurzlebige Prüfreferenz der UIA für select-uia. Verleiht keine Freigabe.
    #[arg(long, value_name = "REFERENCE", value_parser = parse_proposal)]
    #[serde(skip)]
    pub(super) expect_proposal: Option<ExpectedProposal>,
}

// Keep the comparison separate from the selection identity, so that a
// later rollback can still reconstruct the original request from the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectedProposal {
    expires: i64,
    reference: ContentDigest,
}

fn parse_proposal(raw: &str) -> Result<ExpectedProposal, String> {
    let (until, key) = raw.split_once('.').ok_or(BAD_ARGS)?;
    let expires: i64 = until.parse().map_err(|_| BAD_ARGS)?;
    let reference: ContentDigest = key.parse().map_err(|_| BAD_ARGS)?;
    if expires <= 0 || raw != format!("{expires}.{reference}") {
        return Err(BAD_ARGS.into());
    }
    Ok(ExpectedProposal { expires, reference })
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
    pub(super) fn validate(&self) -> Result<(), String> {
        let model = matches!(self.goal, Goal::SelectModel | Goal::CheckProvider);
        let device = matches!(self.goal, Goal::CheckDevice | Goal::Handoff);
        if self.provider.is_some() != model
            || self.model.is_some() != model
            || (self.goal != Goal::Handoff
                && self.definition.is_some() != (self.goal == Goal::SelectUia))
            || (self.expect_proposal.is_some() && self.goal != Goal::SelectUia)
            || self.device.is_some() != device
            || self.instance.is_some() != device
            || self.source_receipt.is_some()
                != matches!(self.goal, Goal::Handoff | Goal::RestoreSelection)
        {
            return Err(BAD_ARGS.into());
        }
        for id in [
            &self.provider,
            &self.model,
            &self.definition,
            &self.device,
            &self.instance,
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
pub(super) enum Evidence {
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
        )
    }

    pub(super) fn next(self) -> &'static str {
        match self {
            Self::BootstrapReady => "harw_onboard_or_skip",
            Self::ProfileModelSelected | Self::ProfileUiaSelected | Self::SelectionRestored => {
                "next_start_only_verify_connection_separately"
            }
            Self::HomePrivate => "harw_setup_status",
            Self::CredentialUnavailable | Self::CredentialRejected => {
                "repair_reference_in_trusted_provider_setup_then_replan"
            }
            Self::ModelMissing => "review_provider_catalog_then_replan",
            Self::CatalogIncomplete => "check_remaining_models_in_native_provider_setup",
            Self::EndpointUnavailable => "check_endpoint_and_service_then_replan",
            Self::InvalidResponse => "review_endpoint_compatibility_then_replan",
            Self::ModelListed => "model_list_only_inference_not_tested",
            Self::LocalSessionHello => "session_hello_only_remote_readiness_not_tested",
            Self::DeviceAuthorized => "permission_only_client_attachment_not_tested",
            Self::SetupNoteSaved => "review_in_scoped_notebook",
            Self::Uncertain => "verify_original_receipt_before_new_admission",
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

fn prepare(
    site: &Site,
    args: &PlanArgs,
    issued: i64,
    nonce: ContentDigest,
) -> Result<(Review, Value), String> {
    args.validate()?;
    let root = site.root()?;
    let change = match args.goal {
        Goal::Bootstrap => bootstrap::prepare(site, root.as_ref())?,
        Goal::ProtectHome => {
            let root = root.as_ref().ok_or(STORAGE)?;
            let mode = root.metadata().map_err(|_| STORAGE)?.mode() & 0o7777;
            if mode & 0o7700 != 0o700 {
                return Err("Diese Rechte müssen am Ziel manuell geprüft werden.".into());
            }
            Change {
                before: digest(&(site.scope, mode))?,
                after: Some(digest(&(site.scope, 0o700u32))?),
                satisfied: mode == 0o700,
                preview: json!({"operation":"restrict_home_only", "from":format!("{mode:04o}"), "to":"0700", "recursive":false}),
            }
        }
        _ => {
            let root = root
                .as_ref()
                .ok_or("Zuerst das lokale Home mit harw setup plan einrichten.")?;
            private(root)?;
            match args.goal {
                Goal::SelectUia if args.expect_proposal.is_some() => {
                    let expected = args.expect_proposal.ok_or(CHANGED)?;
                    live(expected.expires)?;
                    if expected.expires > issued.saturating_add(PLAN_TTL) {
                        return Err(CHANGED.into());
                    }
                    let (mut change, proposal, _) =
                        selection::proposal(site, root, args, expected.expires)?;
                    if proposal.review_key()
                        != format!("{}.{}", expected.expires, expected.reference)
                    {
                        return Err(CHANGED.into());
                    }
                    change.preview["matched_proposal"] = json!(proposal);
                    change
                }
                Goal::SelectModel | Goal::SelectUia | Goal::CheckProvider => {
                    selection::prepare(site, root, args)?
                }
                Goal::RestoreSelection => selection::restore::prepare(site, root, args)?,
                Goal::CheckGateway => probe::gateway_plan(site, root)?,
                Goal::CheckDevice | Goal::Handoff => personal::prepare(site, root, args, issued)?,
                _ => return Err(BAD_ARGS.into()),
            }
        }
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
        },
        change.preview,
    ))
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
    if prepare(site, args, review.issued, review.nonce)?.0 != *review {
        return Err(CHANGED.into());
    }
    site.fence(review.root.ok_or(CHANGED)?)?;
    live(deadline)
}

pub(super) async fn run(home: &Path, action: SetupAction) -> Result<Value, String> {
    let site = Site::open(home)?;
    match action {
        SetupAction::Plan(args) => {
            let mut random = [0; 32];
            getrandom::fill(&mut random).map_err(|_| STORAGE)?;
            let (review, preview) = prepare(&site, &args, now(), ContentDigest::of(&random))?;
            Ok(json!({
                "version":1, "state":"awaiting_confirmation", "goal":review.goal,
                "target":site.scope, "profile":site.profile_name, "platform":std::env::consts::OS,
                "architecture":std::env::consts::ARCH, "release":env!("CARGO_PKG_VERSION"),
                "owner":"local_operator", "review":preview, "revision":review.before,
                "already_satisfied":review.satisfied, "requires_effect_approval":review.sensitive(),
                "expires_at_unix":review.deadline(), "confirm":review.confirm()?,
                "receipt_id":review.id()?, "next":"repeat_goal_and_ids_with_setup_resume_and_confirm",
                "model_invocations":0, "automatic_repairs":false, "writes":false,
            }))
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
        SetupAction::Status => Err(BAD_ARGS.into()),
    }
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
        if receipt.phase != Phase::Admitted {
            return project(site, args, receipt, true);
        }
        // A completed local write can be reconciled by an independent read.
        // For a handoff, the live membership lookup requires its own fresh
        // read-only approval. Never repeat an interrupted endpoint request.
        if args.goal == Goal::Handoff {
            let proof = receipt.proof.ok_or(CHANGED)?;
            let check = digest(&("harw.setup.reconcile-handoff/v1", id, proof))?;
            let Some(token) = resume.approve_effect.as_deref() else {
                let second = now();
                let (again, preview) = prepare(site, args, issued, nonce)?;
                if receipt.review != again {
                    return Err(CHANGED.into());
                }
                return Ok(json!({
                    "version":1,"state":"awaiting_effect_approval","goal":args.goal,
                    "target":site.scope,"receipt_id":id,"original_review":preview,
                    "operation":"read_existing_handoff_only","writes_notebook":false,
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
            personal::readback(site, args, &current.review, proof, until).await?;
            current.finish(Evidence::SetupNoteSaved);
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
        prepare(site, args, issued, nonce)?
    };
    if review.id()? != id || review.confirm()? != resume.confirm {
        return Err(CHANGED.into());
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
    let needs_device = matches!(args.goal, Goal::CheckDevice | Goal::Handoff);
    let proof = if review.sensitive() || recovery {
        let Some(token) = resume.approve_effect.as_deref() else {
            // The first confirmation permits one local proof lookup only.
            let proof = if needs_device {
                exact(site, args, &review, deadline)?;
                Some(personal::proof(site, args, &review, deadline).await?)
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
            if args.goal != Goal::Bootstrap {
                exact(site, args, &review, deadline)?;
            } else {
                bootstrap::ensure_target(site, &journal.root, &review)?;
            }
            let receipt = Receipt::new(review, observed, proof);
            journal.save(&receipt)?;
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
    let review = &receipt.review;
    site.fence(receipt.root)?;
    live(deadline)?;
    match args.goal {
        Goal::Bootstrap => {
            if !review.satisfied {
                bootstrap::apply(site, journal, receipt, deadline)?;
            }
            bootstrap::verified(site, &journal.root)?;
            receipt.installation = Some(site.installation(&journal.root)?);
            Ok(Evidence::BootstrapReady)
        }
        Goal::ProtectHome => {
            use std::os::unix::fs::PermissionsExt as _;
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
        Goal::SelectModel | Goal::SelectUia => {
            selection::apply(site, &journal.root, args, review, deadline)
        }
        Goal::RestoreSelection => {
            selection::restore::apply(site, &journal.root, args, review, deadline)
        }
        Goal::CheckProvider => probe::provider(site, args, review, deadline).await,
        Goal::CheckGateway => probe::gateway(site, args, review, deadline).await,
        Goal::CheckDevice | Goal::Handoff => {
            personal::apply(site, args, review, receipt.proof.ok_or(CHANGED)?, deadline).await
        }
    }
}

fn reconcile(site: &Site, args: &PlanArgs, receipt: &Receipt) -> Result<Option<Evidence>, String> {
    let root = site.require_root()?;
    site.fence(receipt.root)?;
    match args.goal {
        Goal::Bootstrap => Ok(bootstrap::verified(site, &root)
            .ok()
            .filter(|_| {
                receipt.installation.is_some()
                    && site.installation(&root).ok() == receipt.installation
            })
            .map(|_| Evidence::BootstrapReady)),
        Goal::ProtectHome => Ok(private(&root).ok().map(|()| Evidence::HomePrivate)),
        Goal::SelectModel | Goal::SelectUia => {
            Ok(selection::verified(site, &root, args, &receipt.review).ok())
        }
        Goal::RestoreSelection => {
            Ok(selection::restore::verified(site, &root, args, &receipt.review).ok())
        }
        _ => Ok(None),
    }
}

fn project(site: &Site, args: &PlanArgs, receipt: &Receipt, replay: bool) -> Result<Value, String> {
    receipt.review.binds(site, args)?;
    site.fence(receipt.root)?;
    let live_effect = matches!(
        args.goal,
        Goal::CheckProvider | Goal::CheckGateway | Goal::CheckDevice | Goal::Handoff
    );
    let observed = if live_effect {
        prepare(site, args, receipt.review.issued, receipt.review.nonce)
            .is_ok_and(|(review, _)| review == receipt.review)
    } else {
        reconcile(site, args, receipt)?.is_some()
    };
    let state = match (receipt.phase, observed) {
        (Phase::Admitted, _) => "uncertain",
        (_, false) => "drift",
        (Phase::Verified, true) => "verified",
        (Phase::Blocked, true) => "blocked",
    };
    Ok(json!({
        "version":1, "state":state, "goal":receipt.review.goal, "receipt_id":receipt.review.id()?,
        "target":site.scope, "observed_at_unix":receipt.observed, "evidence":receipt.evidence,
        "verified_at_endpoint":matches!(args.goal, Goal::CheckProvider | Goal::CheckGateway | Goal::CheckDevice)
            && receipt.phase == Phase::Verified,
        "local_state_matches":observed,
        "replayed":replay, "already_satisfied":receipt.review.satisfied,
        "endpoint_repeated":false, "historical_probe":replay && live_effect,
        "next":if state=="drift" {"review_current_state_and_replan"} else {receipt.evidence.next()},
    }))
}

#[cfg(test)]
mod tests;
