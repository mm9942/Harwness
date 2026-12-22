//! One active setup plan per profile, kept beside the receipts it refers
//! to. It stores step names, opaque receipt IDs and what the operator
//! skipped. Success is derived from receipts and never written here.

use std::collections::{BTreeMap, BTreeSet};

use harw_fsutil::AtomicWriteOutcome;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::{
    flow::{Review, adapter, now, observe, random},
    graph::{StepId, StepState, Topology},
    journal::{Journal, Phase},
    local::{STORAGE, Site, digest},
};

pub(super) const MISSING: &str =
    "Kein Einrichtungsplan vorhanden. Mit harw setup start einen Plan anlegen.";
const ACTIVE: &str = "Für dieses Profil gibt es bereits einen Einrichtungsplan. Mit harw setup progress prüfen oder mit harw setup cancel beenden.";
const ENDED: &str = "Einrichtungsplan ist beendet. Mit harw setup start einen neuen Plan anlegen.";
const STALE: &str = "Einrichtungsplan gehört zu einem früheren Stand dieser Installation. Mit harw setup cancel beenden und neu beginnen.";
const UNSETTLED: &str = "Ein Schritt des beendeten Plans hat kein gesichertes Ergebnis. Zuerst mit dem ursprünglichen setup resume abschließen oder den Beleg lokal archivieren.";
const NOT_OPTIONAL: &str =
    "Nur optionale Schritte des aktiven Einrichtungsplans können übersprungen werden.";
const NOT_SKIPPABLE: &str = "Dieser Schritt ist bereits belegt oder noch nicht abgeglichen. Mit harw setup progress prüfen.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetupPlan {
    pub(super) version: u8,
    pub(super) id: ContentDigest,
    pub(super) topology: Topology,
    pub(super) scope: ContentDigest,
    pub(super) created: i64,
    pub(super) skipped: BTreeSet<StepId>,
    pub(super) receipts: BTreeMap<StepId, ContentDigest>,
    pub(super) revision: u64,
    #[serde(default)]
    pub(super) cancelled: bool,
}

impl SetupPlan {
    fn valid(&self) -> bool {
        let steps = self.topology.steps();
        self.version == 1
            && self.revision >= 1
            && (0..=now()).contains(&self.created)
            && self
                .skipped
                .iter()
                .all(|id| steps.iter().any(|step| step.id == *id && !step.required))
            && self
                .receipts
                .keys()
                .all(|id| steps.iter().any(|step| step.id == *id))
    }

    /// Whether the plan may still admit or change a step.
    pub(super) fn open(&self, site: &Site) -> Result<(), String> {
        if self.cancelled {
            return Err(ENDED.into());
        }
        if self.scope != site.scope {
            return Err(STALE.into());
        }
        Ok(())
    }
}

// The scope contains the release. Keyed by it, a plan would vanish after an
// update instead of being shown as stale.
fn slot(site: &Site) -> Result<ContentDigest, String> {
    digest(&("harw.setup.active-plan/v1", &site.profile_name))
}

fn file(site: &Site) -> Result<String, String> {
    Ok(format!("active-plan-{}", slot(site)?))
}

/// Never creates the journal directory.
pub(super) fn read(site: &Site) -> Result<Option<SetupPlan>, String> {
    match Journal::observe(site, slot(site)?)? {
        Some(journal) => load(&journal),
        None => Ok(None),
    }
}

pub(super) fn load(journal: &Journal<'_>) -> Result<Option<SetupPlan>, String> {
    let Some(bytes) = journal.entry(&file(journal.site)?)? else {
        return Ok(None);
    };
    let plan: SetupPlan = serde_json::from_str(&bytes).map_err(|_| STORAGE)?;
    if !plan.valid() {
        return Err(STORAGE.into());
    }
    Ok(Some(plan))
}

fn store(journal: &Journal<'_>, plan: &SetupPlan) -> Result<(), String> {
    let bytes = serde_json::to_vec(plan).map_err(|_| STORAGE)?;
    match journal.replace(&file(journal.site)?, &bytes)? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(
            "Einrichtungsplan nicht sicher synchronisiert. Mit harw setup progress prüfen.".into(),
        ),
    }
}

/// Point the plan at a receipt which was previewed in it. The caller holds
/// the lock and has already saved the receipt.
pub(super) fn record(
    journal: &Journal<'_>,
    review: &Review,
    id: ContentDigest,
) -> Result<(), String> {
    let Some(bound) = review.plan else {
        return Ok(());
    };
    let Some(mut plan) = load(journal)?.filter(|plan| plan.id == bound) else {
        return Ok(());
    };
    let step = plan.topology.step_for(review.goal).ok_or(STORAGE)?;
    if plan.receipts.get(&step.id) == Some(&id) {
        return Ok(());
    }
    plan.receipts.insert(step.id, id);
    plan.revision = plan.revision.checked_add(1).ok_or(STORAGE)?;
    store(journal, &plan)
}

/// Close the gap between saving a receipt and recording it. A newer
/// receipt of the same step is never replaced by an older one. An unreadable
/// plan has nothing to rejoin and must not strand the receipt itself.
pub(super) fn rejoin(site: &Site, review: &Review, id: ContentDigest) -> Result<(), String> {
    let Some(bound) = review.plan else {
        return Ok(());
    };
    let unrecorded = |plan: &SetupPlan| {
        plan.id == bound
            && plan
                .topology
                .step_for(review.goal)
                .is_some_and(|step| !plan.receipts.contains_key(&step.id))
    };
    if !matches!(read(site), Ok(Some(plan)) if unrecorded(&plan)) {
        return Ok(());
    }
    let journal = Journal::lock(site, site.require_root()?, id)?;
    if load(&journal)?.as_ref().is_some_and(unrecorded) {
        record(&journal, review, id)?;
    }
    Ok(())
}

/// Creates at most an empty private home. Approves and runs nothing.
pub(super) fn start(site: &Site, topology: Topology) -> Result<(), String> {
    let root = match site.root()? {
        Some(root) => root,
        None => site.create_root()?,
    };
    let journal = Journal::lock(site, root, slot(site)?)?;
    match load(&journal)? {
        Some(previous) if !previous.cancelled => return Err(ACTIVE.into()),
        Some(previous) => {
            for step in previous.topology.steps() {
                let Some(id) = previous.receipts.get(&step.id) else {
                    continue;
                };
                if !adapter(step.goal).repeatable() && journal.phase(*id)? == Some(Phase::Admitted)
                {
                    return Err(UNSETTLED.into());
                }
            }
        }
        None => journal.room()?,
    }
    store(
        &journal,
        &SetupPlan {
            version: 1,
            id: random()?,
            topology,
            scope: site.scope,
            created: now(),
            skipped: BTreeSet::new(),
            receipts: BTreeMap::new(),
            revision: 1,
            cancelled: false,
        },
    )
}

// `change` reports whether anything has to be written.
fn edit(
    site: &Site,
    change: impl FnOnce(&mut SetupPlan) -> Result<bool, String>,
) -> Result<(), String> {
    // Without a plan, locking would create the journal directory.
    read(site)?.ok_or(MISSING)?;
    let journal = Journal::lock(site, site.require_root()?, slot(site)?)?;
    let mut plan = load(&journal)?.ok_or(MISSING)?;
    if change(&mut plan)? {
        plan.revision = plan.revision.checked_add(1).ok_or(STORAGE)?;
        store(&journal, &plan)?;
    }
    Ok(())
}

pub(super) fn skip(site: &Site, id: StepId) -> Result<(), String> {
    edit(site, |plan| {
        plan.open(site)?;
        if !plan
            .topology
            .steps()
            .iter()
            .any(|step| step.id == id && !step.required)
        {
            return Err(NOT_OPTIONAL.into());
        }
        if plan.skipped.contains(&id) {
            return Ok(false);
        }
        let settled = observe(site, plan, true)?
            .step(id)
            .is_none_or(|step| step.state.in_flight() || step.state == StepState::Verified);
        if settled {
            return Err(NOT_SKIPPABLE.into());
        }
        Ok(plan.skipped.insert(id))
    })
}

pub(super) fn unskip(site: &Site, id: StepId) -> Result<(), String> {
    edit(site, |plan| {
        plan.open(site)?;
        Ok(plan.skipped.remove(&id))
    })
}

/// Stops new admissions only. Receipts and their recovery stay available.
pub(super) fn cancel(site: &Site) -> Result<(), String> {
    edit(site, |plan| {
        Ok(!std::mem::replace(&mut plan.cancelled, true))
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use clap::Parser as _;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        cli::{Cli, Command},
        setup_cmd::{flow::run, journal::DIR},
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    async fn setup(home: &Path, argv: &[&str]) -> TestResult<Value> {
        let cli = Cli::try_parse_from([&["harw", "setup"][..], argv].concat())?;
        let Some(Command::Setup { action }) = cli.command else {
            return Err("unexpected command".into());
        };
        Ok(run(home, action).await?)
    }

    fn text(result: &Value, field: &str) -> TestResult<String> {
        Ok(result[field].as_str().ok_or("missing field")?.to_owned())
    }

    async fn preview(home: &Path, step: &[&str]) -> TestResult<Value> {
        setup(home, &[&["plan", "--in-plan"][..], step].concat()).await
    }

    // Both confirmations of one step, as the operator would give them.
    async fn confirm(home: &Path, step: &[&str], plan: &Value) -> TestResult<Value> {
        let token = text(plan, "confirm")?;
        let resume = [&["resume"][..], step, &["--confirm", token.as_str()][..]].concat();
        let first = setup(home, &resume).await?;
        if first["state"] != "awaiting_effect_approval" {
            return Ok(first);
        }
        let effect = text(&first, "approve_effect")?;
        setup(
            home,
            &[&resume[..], &["--approve-effect", effect.as_str()][..]].concat(),
        )
        .await
    }

    async fn apply(home: &Path, step: &[&str]) -> TestResult<Value> {
        let plan = preview(home, step).await?;
        assert!(plan["setup_plan"].is_string());
        confirm(home, step, &plan).await
    }

    fn state<'a>(progress: &'a Value, id: &str) -> TestResult<&'a Value> {
        progress["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|step| step["id"] == id))
            .ok_or_else(|| "missing step".into())
    }

    fn entries(dir: &Path) -> TestResult<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    fn configured(home: &Path, auth: &str) -> TestResult<PathBuf> {
        let profile = crate::home::ensure_home(home)?.profile_dir;
        fs::write(
            profile.join("models/fixture-model.toml"),
            "id = \"fixture-model\"\nprovider = \"fixture\"\ncontext_window = 32768\n",
        )?;
        fs::write(
            profile.join("providers/fixture.toml"),
            format!(
                "name = \"fixture\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:38348/v1\"\nenabled = true\n{auth}\n"
            ),
        )?;
        Ok(profile)
    }

    fn model(step: &str) -> [&str; 6] {
        [
            "--step",
            step,
            "--provider",
            "fixture",
            "--model-id",
            "fixture-model",
        ]
    }

    // An interrupted effect leaves exactly this receipt behind.
    fn interrupt(home: &Path, id: &str) -> TestResult {
        let path = home.join(DIR).join(id);
        let mut receipt: Value = serde_json::from_slice(&fs::read(&path)?)?;
        receipt["phase"] = json!("admitted");
        receipt["evidence"] = json!("uncertain");
        receipt["installation"] = Value::Null;
        fs::write(&path, serde_json::to_vec(&receipt)?)?;
        Ok(())
    }

    #[tokio::test]
    async fn a_plan_starts_on_a_missing_home_and_carries_the_bootstrap() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("private-path-marker");
        let empty = setup(&home, &["progress"]).await?;
        assert_eq!(empty["state"], "not_started");
        assert!(empty.get("counts").is_none());
        assert_eq!(
            setup(&home, &["next"]).await?["action"],
            Value::from("start_plan")
        );
        for argv in [
            &["cancel"][..],
            &["skip", "--step", "select-model"],
            &["plan", "--in-plan"],
        ] {
            assert!(setup(&home, argv).await.is_err());
        }
        assert!(!home.exists());

        let started = setup(&home, &["start", "--topology", "this-computer"]).await?;
        assert_eq!(started["state"], "active");
        assert_eq!(state(&started, "protect_home")?["state"], "verified");
        assert_eq!(state(&started, "bootstrap")?["state"], "ready");
        assert_eq!(state(&started, "select_model")?["state"], "draft");
        assert_eq!(entries(&home)?, [DIR]);
        assert_eq!(entries(&home.join(DIR))?.len(), 1);
        let next = setup(&home, &["next"]).await?;
        assert_eq!(
            next["command"],
            "harw setup plan --in-plan --step bootstrap"
        );
        assert!(next["confirm"].is_null());
        assert!(preview(&home, &model("select-model")).await.is_err());

        let done = apply(&home, &["--step", "bootstrap"]).await?;
        assert_eq!(done["state"], "verified");
        let progress = setup(&home, &["progress"]).await?;
        let step = state(&progress, "bootstrap")?;
        assert_eq!(step["state"], "verified");
        assert_eq!(step["evidence"], "bootstrap_ready");
        assert_eq!(step["receipt_id"], done["receipt_id"]);
        assert_eq!(progress["state"], "complete");
        assert_eq!(progress["counts"]["required_verified"], 2);
        assert!(!progress.to_string().contains("private-path-marker"));
        assert_eq!(
            setup(&home, &["next"]).await?["action"],
            Value::from("setup_complete")
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_token_dies_with_its_plan_and_never_becomes_a_single_step() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let start = ["start", "--topology", "this-computer"];
        let step = ["--step", "bootstrap"];
        setup(&home, &start).await?;
        assert!(setup(&home, &start).await.is_err());
        let plan = preview(&home, &step).await?;
        let ended = setup(&home, &["cancel"]).await?;
        assert_eq!(ended["state"], "cancelled");
        assert_eq!(
            setup(&home, &["cancel"]).await?["revision"],
            ended["revision"]
        );
        assert!(confirm(&home, &step, &plan).await.is_err());
        assert!(preview(&home, &step).await.is_err());
        let renewed = setup(&home, &start).await?;
        assert_eq!(renewed["state"], "active");
        assert_ne!(renewed["plan"], ended["plan"]);
        assert!(confirm(&home, &step, &plan).await.is_err());
        assert_eq!(entries(&home)?, [DIR]);
        assert_eq!(entries(&home.join(DIR))?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_optional_steps_can_be_skipped() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        setup(&home, &["start", "--topology", "this-computer"]).await?;
        for refused in ["bootstrap", "check-gateway"] {
            assert!(setup(&home, &["skip", "--step", refused]).await.is_err());
        }
        let skip = ["skip", "--step", "select-model"];
        let skipped = setup(&home, &skip).await?;
        assert_eq!(state(&skipped, "select_model")?["state"], "skipped");
        let dependent = state(&skipped, "check_provider")?;
        assert_eq!(dependent["state"], "blocked");
        assert_eq!(dependent["reason"], "dependency_skipped");
        assert_eq!(setup(&home, &skip).await?["revision"], skipped["revision"]);
        let back = setup(&home, &["unskip", "--step", "select-model"]).await?;
        assert_eq!(state(&back, "select_model")?["state"], "draft");
        assert_eq!(state(&back, "check_provider")?["state"], "draft");
        Ok(())
    }

    #[tokio::test]
    async fn a_later_selection_keeps_the_earlier_one_verified_without_naming_it() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let profile = configured(home, "auth_header = \"none\"")?;
        let dir = profile.join("agents/setup-uia");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.setup-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"Fixture\"\ndescription = \"Setup fixture\"\n",
        )?;
        fs::write(dir.join("identity.md"), "fixture identity")?;

        setup(home, &["start", "--topology", "personal-assistant"]).await?;
        assert_eq!(
            apply(home, &model("select-model")).await?["state"],
            "verified"
        );
        let uia = [
            "--step",
            "select-uia",
            "--definition",
            "harwness.agent.setup-uia@1",
        ];
        assert_eq!(apply(home, &uia).await?["state"], "verified");
        let progress = setup(home, &["progress"]).await?;
        for (id, evidence) in [
            ("select_model", "profile_model_selected"),
            ("select_uia", "profile_uia_selected"),
        ] {
            let step = state(&progress, id)?;
            assert_eq!(step["state"], "verified");
            assert_eq!(step["evidence"], evidence);
            assert!(step.get("reason").is_none());
        }
        // A probe of anything else could never satisfy this plan.
        let mut other = model("check-provider");
        other[5] = "other-model";
        assert!(preview(home, &other).await.is_err());

        let site = Site::open(home)?;
        let stored = fs::read_to_string(home.join(DIR).join(file(&site)?))?;
        let next = setup(home, &["next"]).await?;
        let path = home.to_str().ok_or("path")?;
        for output in [stored, progress.to_string(), next.to_string()] {
            for private in ["fixture", "setup-uia", "127.0.0.1", path] {
                assert!(!output.contains(private), "{private}");
            }
        }

        // Withdrawing the selection reopens the step.
        let config = profile.join("config.toml");
        let edited = fs::read_to_string(&config)?
            .replace("default_provider", "# default_provider")
            .replace("default_model", "# default_model");
        fs::write(&config, edited)?;
        let step = setup(home, &["progress"]).await?;
        let step = state(&step, "select_model")?;
        assert_eq!(step["state"], "awaiting_input");
        assert_eq!(step["reason"], "drift");
        Ok(())
    }

    #[tokio::test]
    async fn an_unknown_probe_outcome_is_never_repeated_in_the_same_plan() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        // The missing key ends the probe before any request.
        configured(
            &home,
            &format!(
                "auth = \"file:{}\"\nauth_header = \"bearer\"",
                home.join("secrets/test-key").display()
            ),
        )?;
        let start = ["start", "--topology", "this-computer"];
        setup(&home, &start).await?;
        apply(&home, &model("select-model")).await?;
        let step = model("check-provider");
        let plan = preview(&home, &step).await?;
        let result = confirm(&home, &step, &plan).await?;
        assert_eq!(result["evidence"], "credential_unavailable");
        let progress = setup(&home, &["progress"]).await?;
        let failed = state(&progress, "check_provider")?;
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["reason"], "probe_negative");

        let id = text(&result, "receipt_id")?;
        interrupt(&home, &id)?;
        let progress = setup(&home, &["progress"]).await?;
        assert_eq!(state(&progress, "check_provider")?["state"], "uncertain");
        assert!(!progress.to_string().contains(&text(&plan, "confirm")?));
        assert!(preview(&home, &step).await.is_err());
        let next = setup(&home, &["next"]).await?;
        assert_eq!(next["action"], "reconcile_original_receipt");
        assert_eq!(next["confirm"], plan["confirm"]);
        {
            let site = Site::open(&home)?;
            let _held = Journal::lock(&site, site.require_root()?, id.parse()?)?;
            let progress = setup(&home, &["progress"]).await?;
            assert_eq!(state(&progress, "check_provider")?["state"], "running");
        }
        // The probe changes nothing, so a new plan may ask again.
        setup(&home, &["cancel"]).await?;
        assert_eq!(setup(&home, &start).await?["state"], "active");
        Ok(())
    }

    #[tokio::test]
    async fn a_new_plan_waits_for_an_unsettled_bootstrap() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let start = ["start", "--topology", "this-computer"];
        setup(&home, &start).await?;
        let done = apply(&home, &["--step", "bootstrap"]).await?;
        let id = text(&done, "receipt_id")?;
        interrupt(&home, &id)?;
        setup(&home, &["cancel"]).await?;
        assert!(setup(&home, &start).await.is_err());
        // An archived receipt no longer blocks.
        fs::rename(home.join(DIR).join(&id), temp.path().join("archived"))?;
        assert_eq!(setup(&home, &start).await?["state"], "active");
        Ok(())
    }

    #[tokio::test]
    async fn a_receipt_saved_just_before_a_crash_rejoins_its_plan() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let step = ["--step", "bootstrap"];
        setup(&home, &["start", "--topology", "this-computer"]).await?;
        let plan = preview(&home, &step).await?;
        let done = confirm(&home, &step, &plan).await?;
        let site = Site::open(&home)?;
        edit(&site, |plan| {
            plan.receipts.clear();
            Ok(true)
        })?;
        assert_eq!(confirm(&home, &step, &plan).await?["replayed"], true);
        let progress = setup(&home, &["progress"]).await?;
        assert_eq!(
            state(&progress, "bootstrap")?["receipt_id"],
            done["receipt_id"]
        );
        // A damaged plan admits nothing but keeps the receipt recoverable.
        fs::write(home.join(DIR).join(file(&site)?), "damaged")?;
        assert!(setup(&home, &["progress"]).await.is_err());
        assert!(preview(&home, &step).await.is_err());
        assert_eq!(confirm(&home, &step, &plan).await?["replayed"], true);
        Ok(())
    }

    #[tokio::test]
    async fn a_plan_of_another_release_is_stale_until_it_is_cancelled() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let start = ["start", "--topology", "this-computer"];
        setup(&home, &start).await?;
        let site = Site::open(&home)?;
        edit(&site, |plan| {
            plan.scope = ContentDigest::of(b"other release");
            Ok(true)
        })?;
        let progress = setup(&home, &["progress"]).await?;
        assert_eq!(progress["state"], "stale");
        assert_eq!(
            setup(&home, &["next"]).await?["action"],
            "cancel_and_start_new_plan"
        );
        assert!(preview(&home, &["--step", "bootstrap"]).await.is_err());
        assert!(setup(&home, &start).await.is_err());
        setup(&home, &["cancel"]).await?;
        assert_eq!(setup(&home, &start).await?["state"], "active");
        Ok(())
    }
}
