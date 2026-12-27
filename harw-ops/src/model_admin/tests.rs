use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use harw_config::{
    ConfigWriter, ExternalUse, ModelField, ModelPrefs, ModelRef, ModelUse, ProviderToml,
};
use harw_operations::session_control::NullSessionController;
use harw_operations::{
    OpContext, OpError, OpOutput, ServiceMap, SharedSessionController, Surface,
    registry::OperationRegistry,
};
use harw_provider_http::discovery::DiscoveredModel;
use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind, TokenUsage};
use tempfile::TempDir;

use super::document::{Document, EditError, check_result};
use super::*;
use crate::test_support::{TestError, TestResult, ctx};

/// Steht in Dateien, deren Inhalt nie in einem Text erscheinen darf.
const MARKER: &str = "geheimer-dateiinhalt";

struct Uses(Result<Vec<ExternalUse>, String>);

impl ModelUseSource for Uses {
    fn with_stable_uses(
        &self,
        _: &harw_home::ResolvedHomeContext,
        action: &mut dyn FnMut(),
    ) -> Result<(), String> {
        action();
        Ok(())
    }

    fn uses(&self) -> Result<Vec<ExternalUse>, String> {
        self.0.clone()
    }
}

/// Ein Home mit den Anbietern `a` (Liste mit drei Modellen) und `b` (leere
/// Liste, ein Modell).
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let fixture = Self {
            dir: tempfile::tempdir().map_err(ctx("tempdir"))?,
        };
        fixture.write(
            "profiles/default/config.toml",
            "default_provider = \"a\"\ndefault_model = \"main\"\n",
        )?;
        fixture.provider("a", &["main", "extra", "old"])?;
        fixture.provider("b", &[])?;
        // Das kleinste bekannte Fenster: das abgeleitete schnelle Modell ist
        // damit das Hauptmodell.
        fixture.model("a", "main", "context_window = 1000\n")?;
        fixture.model("a", "extra", "")?;
        fixture.model("a", "old", "")?;
        fixture.model("b", "solo", "")?;
        Ok(fixture)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, text: &str) -> TestResult {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(ctx("Verzeichnis"))?;
        }
        std::fs::write(path, text).map_err(ctx("Datei schreiben"))
    }

    fn read(&self, relative: &str) -> TestResult<String> {
        std::fs::read_to_string(self.path(relative)).map_err(ctx("Datei lesen"))
    }

    fn provider(&self, name: &str, models: &[&str]) -> TestResult {
        self.write(
            &format!("profiles/default/providers/{name}.toml"),
            &provider_text(name, models),
        )
    }

    fn model(&self, provider: &str, id: &str, extra: &str) -> TestResult {
        self.write(
            &format!("profiles/default/models/{provider}-{id}.toml"),
            &format!("id = {id:?}\nprovider = {provider:?}\n{extra}"),
        )
    }

    fn prefs(&self, text: &str) -> TestResult {
        self.write(
            "profiles/default/model-prefs.toml",
            &format!("version = 1\n{text}"),
        )
    }

    fn list(&self, provider: &str) -> TestResult<Vec<String>> {
        let text = self.read(&format!("profiles/default/providers/{provider}.toml"))?;
        toml::from_str::<ProviderToml>(&text)
            .map(|provider| provider.models)
            .map_err(ctx("Anbieter lesen"))
    }

    fn saved_prefs(&self) -> TestResult<ModelPrefs> {
        ModelPrefs::parse(&self.read("profiles/default/model-prefs.toml")?)
            .map_err(ctx("model-prefs lesen"))
    }

    /// Alle Dateien mit Inhalt, ohne Sperrdateien.
    fn snapshot(&self) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
        let mut files = BTreeMap::new();
        let mut open = vec![self.dir.path().to_path_buf()];
        while let Some(directory) = open.pop() {
            for entry in std::fs::read_dir(&directory).map_err(ctx("Verzeichnis lesen"))? {
                let path = entry.map_err(ctx("Eintrag"))?.path();
                if path.is_dir() {
                    open.push(path);
                } else if path.extension().and_then(|ext| ext.to_str()) != Some("lock") {
                    let bytes = std::fs::read(&path).map_err(ctx("Datei lesen"))?;
                    files.insert(path, bytes);
                }
            }
        }
        Ok(files)
    }

    /// Dienste ohne die Quelle der persönlichen UIAs.
    fn bare_services(&self) -> TestResult<ServiceMap> {
        let mut services = ServiceMap::new();
        services.insert(crate::config_util::test_home_context(self.dir.path())?);
        Ok(services)
    }

    fn services(&self, uses: Result<Vec<ExternalUse>, String>) -> TestResult<ServiceMap> {
        let mut services = self.bare_services()?;
        services.insert::<SharedModelUseSource>(Arc::new(Uses(uses)));
        Ok(services)
    }

    fn context(&self) -> TestResult<OpContext> {
        context(self.services(Ok(Vec::new()))?)
    }

    fn plan(&self, change: &ModelChange) -> TestResult<ChangePlan> {
        plan(&self.context()?, change).map_err(ctx("planen"))
    }

    fn apply(&self, change: &ModelChange) -> TestResult<OpOutput> {
        let context = self.context()?;
        let planned = plan(&context, change).map_err(ctx("planen"))?;
        apply(&context, &planned).map_err(ctx("anwenden"))
    }

    /// Plant, erwartet ein Hindernis und prüft, dass nichts geschrieben wird.
    fn refused(&self, services: ServiceMap, change: &ModelChange) -> TestResult<ChangePlan> {
        let before = self.snapshot()?;
        let context = context(services)?;
        let planned = plan(&context, change).map_err(ctx("planen"))?;
        assert!(!planned.blocked_by.is_empty(), "{}", planned.to_text());
        assert!(apply(&context, &planned).is_err());
        assert_eq!(self.snapshot()?, before);
        Ok(planned)
    }
}

fn context(services: ServiceMap) -> TestResult<OpContext> {
    crate::knowledge_test_support::op_context(services)
}

fn provider_text(name: &str, models: &[&str]) -> String {
    format!(
        "name = {name:?}\napi = \"openai-chat\"\nbase_url = \"https://{name}.example.test/v1\"\n\
         auth = \"env:HARW_TEST_UNUSED\"\nmodels = {models:?}\n"
    )
}

fn at(provider: &str, id: &str) -> ModelRef {
    ModelRef::new(provider, id)
}

fn add(provider: &str, id: &str) -> ModelChange {
    ModelChange::Add {
        target: at(provider, id),
        values: OwnValues::default(),
    }
}

fn remove(provider: &str, id: &str) -> ModelChange {
    ModelChange::Remove {
        target: at(provider, id),
        replacement: None,
    }
}

fn replace(target: ModelRef, replacement: ModelRef) -> ModelChange {
    ModelChange::Remove {
        target,
        replacement: Some(replacement),
    }
}

fn hide(provider: &str, id: &str) -> ModelChange {
    ModelChange::Hide {
        provider: provider.to_owned(),
        models: vec![id.to_owned()],
        replacement: None,
    }
}

fn use_preset(name: &str) -> ModelChange {
    ModelChange::UsePreset {
        name: name.to_owned(),
    }
}

fn reported(id: &str) -> DiscoveredModel {
    DiscoveredModel {
        id: id.to_owned(),
        context_length: None,
        max_output_tokens: None,
        input_price_per_mtok: None,
        output_price_per_mtok: None,
        supports_tools: None,
    }
}

fn scan(provider: &str, models: Vec<DiscoveredModel>, prune: bool) -> ModelChange {
    ModelChange::Scan {
        provider: provider.to_owned(),
        reported: models,
        coverage: ScanCoverage::Complete,
        free_only: false,
        prune,
    }
}

fn report(planned: &ChangePlan) -> TestResult<&ScanReport> {
    planned.scan.as_ref().ok_or(TestError::Missing("Bericht"))
}

fn kinds(planned: &ChangePlan) -> Vec<&'static str> {
    planned
        .blocked_by
        .iter()
        .filter_map(|blocked| match blocked {
            Blocked::Used(usage) => Some(usage.usage.kind()),
            _ => None,
        })
        .collect()
}

fn agent(models: &str) -> String {
    format!(
        "schema = \"harwness.agent/v1\"\nid = \"user.agent.probe@1\"\nversion = \"1.0.0\"\n\
         role = \"worker\"\nspecialization = \"probe\"\n\n[tools]\nadmitted = [\"fs.read\"]\n\n\
         [models]\n{models}"
    )
}

// --- Verwendungen ---------------------------------------------------------

#[test]
fn every_kind_of_stored_use_blocks_a_removal() -> TestResult {
    let config = "profiles/default/config.toml";
    let definition = "profiles/default/agents/probe/definition.toml";
    let defaults = "default_provider = \"a\"\ndefault_model = \"main\"\n";
    let cases: Vec<(&str, &str, String)> = vec![
        (
            "default_model",
            config,
            "default_provider = \"a\"\ndefault_model = \"old\"\n".to_owned(),
        ),
        (
            "role",
            config,
            format!("{defaults}uia_provider = \"a\"\nuia_model = \"old\"\n"),
        ),
        (
            "uia_worker",
            config,
            format!("{defaults}[uia_worker_models]\nuia_writer = \"a/old\"\n"),
        ),
        (
            "role",
            config,
            format!("{defaults}[internal_models.explorer]\nprovider = \"a\"\nmodel = \"old\"\n"),
        ),
        (
            "role",
            config,
            format!("{defaults}[session]\ntitle_model = \"a/old\"\n"),
        ),
        (
            "dod_triage",
            config,
            format!("{defaults}[dod.triage]\nmodel = \"a/old\"\n"),
        ),
        (
            "agent",
            definition,
            agent("provider = \"a\"\nmodel = \"old\"\n"),
        ),
        (
            "agent",
            definition,
            agent("provider = \"a\"\nmodel = \"main\"\nfallbacks = [\"a/old\"]\n"),
        ),
        (
            "provider_list",
            "profiles/default/providers/c.toml",
            provider_text("c", &["old"]),
        ),
        (
            "preset",
            "profiles/default/model-prefs.toml",
            "version = 1\n[[preset]]\nname = \"p\"\n[preset.values]\n\
             default_provider = \"a\"\ndefault_model = \"old\"\n"
                .to_owned(),
        ),
        (
            "test_model",
            "profiles/default/model-prefs.toml",
            "version = 1\n[[provider]]\nname = \"a\"\ntest_model = \"old\"\n".to_owned(),
        ),
    ];
    for (kind, path, text) in cases {
        let fixture = Fixture::new()?;
        fixture.write(path, &text)?;
        let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &remove("a", "old"))?;
        assert!(
            kinds(&planned).contains(&kind),
            "{kind}: {}",
            planned.to_text()
        );
    }
    Ok(())
}

#[test]
fn aliases_personal_uias_and_the_live_session_block_a_removal() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.model("a", "old", "aliases = [\"kurz\"]\n")?;
    fixture.write(
        "profiles/default/config.toml",
        "default_provider = \"a\"\ndefault_model = \"kurz\"\n",
    )?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &remove("a", "old"))?;
    assert!(kinds(&planned).contains(&"default_model"));

    let fixture = Fixture::new()?;
    let personal = ExternalUse {
        usage: ModelUse::PersonalUia("p".to_owned()),
        place: "personal uia 'p'".to_owned(),
        layer: None,
        provider: Some("a".to_owned()),
        model: "old".to_owned(),
    };
    let planned = fixture.refused(fixture.services(Ok(vec![personal]))?, &remove("a", "old"))?;
    assert_eq!(kinds(&planned), ["personal_uia"]);

    let controller: SharedSessionController = Arc::new(NullSessionController::new());
    controller
        .set_active_provider("a".to_owned())
        .map_err(|_| TestError::Missing("Sitzung"))?;
    controller
        .set_active_model("old".to_owned())
        .map_err(|_| TestError::Missing("Sitzung"))?;
    let mut services = fixture.services(Ok(Vec::new()))?;
    services.insert::<SharedSessionController>(controller);
    let planned = fixture.refused(services, &remove("a", "old"))?;
    assert_eq!(kinds(&planned), ["live_session"]);
    Ok(())
}

#[test]
fn a_merely_implied_use_is_listed_but_does_not_block() -> TestResult {
    let fixture = Fixture::new()?;
    // Das kleinste bekannte Fenster macht `old` zum abgeleiteten schnellen
    // Modell.
    fixture.model("a", "old", "context_window = 10\n")?;
    let planned = fixture.plan(&remove("a", "old"))?;
    assert!(planned.blocked_by.is_empty(), "{}", planned.to_text());
    assert!(!planned.implied_uses.is_empty());
    assert!(planned.implied_uses.iter().all(|usage| usage.implied));
    Ok(())
}

#[test]
fn a_preview_only_source_cannot_authorize_removal() -> TestResult {
    struct PreviewOnly;

    impl ModelUseSource for PreviewOnly {
        fn uses(&self) -> Result<Vec<ExternalUse>, String> {
            Ok(Vec::new())
        }
    }

    let fixture = Fixture::new()?;
    let mut services = fixture.bare_services()?;
    services.insert::<SharedModelUseSource>(Arc::new(PreviewOnly));
    let context = context(services)?;
    let planned = plan(&context, &remove("a", "old")).map_err(ctx("planen"))?;
    assert!(planned.blocked_by.is_empty(), "{}", planned.to_text());
    let before = fixture.snapshot()?;
    assert!(apply(&context, &planned).is_err());
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn an_unreadable_source_blocks_without_quoting_it() -> TestResult {
    let change = remove("a", "old");

    let fixture = Fixture::new()?;
    let planned = fixture.refused(fixture.services(Err(MARKER.to_owned()))?, &change)?;
    assert_eq!(
        planned.blocked_by,
        [Blocked::Unreadable("personal_uia".to_owned())]
    );
    let planned = fixture.refused(fixture.bare_services()?, &change)?;
    assert_eq!(
        planned.blocked_by,
        [Blocked::Unreadable("personal_uia".to_owned())]
    );

    for path in [
        "profiles/default/model-prefs.toml",
        "model-prefs.toml",
        "profiles/default/agents/probe/definition.toml",
    ] {
        let fixture = Fixture::new()?;
        fixture.write(path, &format!("{MARKER} = = 1\n"))?;
        let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &change)?;
        assert!(
            planned
                .blocked_by
                .iter()
                .any(|blocked| matches!(blocked, Blocked::Unreadable(_))),
            "{path}"
        );
        assert!(!planned.to_text().contains(MARKER), "{path}");
        assert!(!planned.to_json().to_string().contains(MARKER), "{path}");
    }
    Ok(())
}

#[test]
fn uses_of_a_provider_count_unreadable_sources() -> TestResult {
    let fixture = Fixture::new()?;
    let used = provider_uses(&fixture.context()?, "a").map_err(ctx("Verwendungen"))?;
    assert!(used.blocks());
    let free = provider_uses(&fixture.context()?, "b").map_err(ctx("Verwendungen"))?;
    assert!(!free.blocks());
    let unknown =
        provider_uses(&context(fixture.bare_services()?)?, "b").map_err(ctx("Verwendungen"))?;
    assert!(unknown.stored.is_empty());
    assert!(unknown.blocks());
    Ok(())
}

// --- Entfernen --------------------------------------------------------------

#[test]
fn the_last_entry_of_an_allowlist_stays() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.provider("b", &["solo"])?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &remove("b", "solo"))?;
    assert!(planned.blocked_by.contains(&Blocked::LastAllowed));

    fixture.apply(&scan("b", vec![reported("neu")], true))?;
    assert_eq!(fixture.list("b")?, ["solo"]);
    assert!(fixture.path("profiles/default/models/b-solo.toml").exists());
    Ok(())
}

#[test]
fn another_providers_model_with_the_same_id_is_never_touched() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.model("a", "m", "context_window = 5000\n")?;
    fixture.model("b", "m", "")?;
    let original = fixture.read("profiles/default/models/a-m.toml")?;

    let mut model = reported("m");
    model.context_length = Some(9000);
    fixture.apply(&scan("b", vec![model.clone(), reported("solo")], false))?;
    assert!(
        fixture
            .read("profiles/default/models/b-m.toml")?
            .contains("9000")
    );
    fixture.apply(&remove("b", "m"))?;
    assert!(!fixture.path("profiles/default/models/b-m.toml").exists());
    assert_eq!(fixture.read("profiles/default/models/a-m.toml")?, original);

    // Ohne eigene Datei bekommt der Anbieter eine eigene, nicht die fremde.
    let fixture = Fixture::new()?;
    fixture.model("a", "m", "")?;
    let original = fixture.read("profiles/default/models/a-m.toml")?;
    fixture.apply(&scan("b", vec![model, reported("solo")], false))?;
    assert!(fixture.path("profiles/default/models/b@m.toml").exists());
    assert_eq!(fixture.read("profiles/default/models/a-m.toml")?, original);
    Ok(())
}

#[test]
fn all_files_of_the_profile_go_and_foreign_ones_stay() -> TestResult {
    let fixture = Fixture::new()?;
    let text = "id = \"old\"\nprovider = \"a\"\n";
    fixture.write("profiles/default/models/zweite.toml", text)?;
    fixture.write("models/home.toml", text)?;
    fixture.write("echt.toml", text)?;
    let link = fixture.path("profiles/default/models/link.toml");
    std::os::unix::fs::symlink(fixture.path("echt.toml"), &link).map_err(ctx("Symlink"))?;

    let planned = fixture.plan(&remove("a", "old"))?;
    let named = |action: StepAction| -> BTreeSet<PathBuf> {
        planned
            .steps
            .iter()
            .filter(|step| step.action == action)
            .map(|step| step.path.clone())
            .collect()
    };
    assert_eq!(
        named(StepAction::Delete),
        BTreeSet::from([
            fixture.path("profiles/default/models/a-old.toml"),
            fixture.path("profiles/default/models/zweite.toml"),
        ])
    );
    assert_eq!(
        named(StepAction::Keep),
        BTreeSet::from([fixture.path("models/home.toml"), link.clone()])
    );

    fixture.apply(&remove("a", "old"))?;
    assert!(!fixture.path("profiles/default/models/a-old.toml").exists());
    assert!(!fixture.path("profiles/default/models/zweite.toml").exists());
    assert_eq!(fixture.read("models/home.toml")?, text);
    assert!(link.symlink_metadata().is_ok());
    assert_eq!(fixture.read("echt.toml")?, text);
    Ok(())
}

#[test]
fn a_provider_from_home_blocks_and_leaves_no_trace() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write("providers/h.toml", &provider_text("h", &["x", "y"]))?;
    fixture.model("h", "y", "")?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &remove("h", "y"))?;
    assert!(planned.blocked_by.contains(&Blocked::HomeLayer {
        path: Some(fixture.path("providers/h.toml")),
    }));
    assert!(!fixture.path("profiles/default/providers/h.toml").exists());
    assert!(
        !fixture
            .path("profiles/default/providers/h.toml.lock")
            .exists()
    );
    assert!(!fixture.path("profiles/default/config.toml.lock").exists());
    Ok(())
}

#[test]
fn a_removed_model_returns_only_when_added_explicitly() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.apply(&remove("a", "old"))?;
    assert_eq!(fixture.list("a")?, ["main", "extra"]);

    let all = vec![reported("main"), reported("extra"), reported("old")];
    let planned = fixture.plan(&scan("a", all.clone(), false))?;
    assert_eq!(report(&planned)?.removed_still_reported, ["old"]);
    assert!(report(&planned)?.added.is_empty());
    assert!(planned.is_unchanged());

    // Wiederholen ist ein Erfolg ohne Wirkung.
    let before = fixture.snapshot()?;
    fixture.apply(&remove("a", "old"))?;
    assert_eq!(fixture.snapshot()?, before);

    fixture.apply(&add("a", "old"))?;
    assert_eq!(fixture.list("a")?, ["main", "extra", "old"]);
    let planned = fixture.plan(&scan("a", all, false))?;
    assert!(report(&planned)?.removed_still_reported.is_empty());
    Ok(())
}

// --- Aufnehmen, Bearbeiten, Listen ------------------------------------------

#[test]
fn add_appends_and_never_fills_an_empty_list() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.apply(&add("a", "aaa/erstes"))?;
    assert_eq!(fixture.list("a")?, ["main", "extra", "old", "aaa/erstes"]);
    assert_eq!(
        fixture.read("profiles/default/models/a@aaa%2Ferstes.toml")?,
        "id = \"aaa/erstes\"\nprovider = \"a\"\n"
    );
    fixture.apply(&add("b", "zwei"))?;
    assert!(fixture.list("b")?.is_empty());
    Ok(())
}

#[test]
fn own_values_only_change_the_preferences() -> TestResult {
    let fixture = Fixture::new()?;
    let mut before = fixture.snapshot()?;
    let edit = |values: OwnValues, reset: BTreeSet<ModelField>| ModelChange::Edit {
        target: at("a", "extra"),
        values,
        reset,
    };
    fixture.apply(&edit(
        OwnValues {
            name: Some("Zweitmodell".to_owned()),
            context_window: Some(4096),
            ..OwnValues::default()
        },
        BTreeSet::new(),
    ))?;
    let path = fixture.path("profiles/default/model-prefs.toml");
    let mut after = fixture.snapshot()?;
    assert!(after.remove(&path).is_some());
    assert_eq!(after, before);
    let text = fixture.read("profiles/default/model-prefs.toml")?;
    assert!(text.starts_with("version = 1\n"), "{text}");
    let prefs = fixture.saved_prefs()?;
    let own = prefs
        .model(&at("a", "extra"))
        .ok_or(TestError::Missing("eigene Werte"))?;
    assert_eq!(own.context_window, Some(4096));

    // Mit dem letzten eigenen Wert verschwindet der Eintrag.
    fixture.apply(&edit(
        OwnValues::default(),
        BTreeSet::from([ModelField::Name, ModelField::ContextWindow]),
    ))?;
    assert!(fixture.saved_prefs()?.models.is_empty());

    before = fixture.snapshot()?;
    let context = fixture.context()?;
    for (values, reset) in [
        (
            OwnValues {
                context_window: Some(0),
                ..OwnValues::default()
            },
            BTreeSet::new(),
        ),
        (
            OwnValues {
                reasoning: Some(true),
                ..OwnValues::default()
            },
            BTreeSet::from([ModelField::Reasoning]),
        ),
        (
            OwnValues {
                aliases: Some(vec!["main".to_owned()]),
                ..OwnValues::default()
            },
            BTreeSet::new(),
        ),
    ] {
        assert!(matches!(
            plan(&context, &edit(values, reset)),
            Err(OpError::InvalidArguments(_))
        ));
    }
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn dropping_an_alias_in_use_is_refused() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.model("a", "old", "aliases = [\"kurz\"]\n")?;
    fixture.write(
        "profiles/default/config.toml",
        "default_provider = \"a\"\ndefault_model = \"kurz\"\n",
    )?;
    let change = |aliases: &[&str]| ModelChange::Edit {
        target: at("a", "old"),
        values: OwnValues {
            aliases: Some(aliases.iter().map(|alias| (*alias).to_owned()).collect()),
            ..OwnValues::default()
        },
        reset: BTreeSet::new(),
    };
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &change(&["lang"]))?;
    assert_eq!(kinds(&planned), ["default_model"]);
    assert!(
        fixture
            .plan(&change(&["kurz", "lang"]))?
            .blocked_by
            .is_empty()
    );
    Ok(())
}

#[test]
fn hiding_changes_only_the_preferences() -> TestResult {
    let fixture = Fixture::new()?;
    let shown = view(&fixture.context()?, Some("a"), false).map_err(ctx("Übersicht"))?;
    assert_eq!(shown.providers[0].visible, 3);
    assert_eq!(shown.providers[0].hidden(), 0);

    let before = fixture.snapshot()?;
    fixture.apply(&hide("a", "old"))?;
    let mut after = fixture.snapshot()?;
    after.remove(&fixture.path("profiles/default/model-prefs.toml"));
    assert_eq!(after, before);
    let context = fixture.context()?;
    let state = State::load(&context).map_err(ctx("Stand"))?;
    assert!(state.config.find_model(&at("a", "old")).is_some());
    let shown = view(&context, Some("a"), false).map_err(ctx("Übersicht"))?;
    assert_eq!(shown.providers[0].hidden(), 1);
    assert_eq!(shown.providers[0].models.len(), 2);

    // Ein benutztes Modell lässt sich ausblenden, bleibt aber mit Vermerk
    // sichtbar; seine Rolle ändert sich nicht.
    let planned = fixture.plan(&hide("a", "main"))?;
    assert!(planned.blocked_by.is_empty());
    assert!(
        planned
            .warnings
            .iter()
            .any(|text| text.contains("'main' wird benutzt"))
    );
    fixture.apply(&hide("a", "main"))?;
    let shown = view(&fixture.context()?, Some("a"), false).map_err(ctx("Übersicht"))?;
    let main = shown.providers[0]
        .models
        .iter()
        .find(|model| model.target.id == "main")
        .ok_or(TestError::Missing("main"))?;
    assert!(main.hidden_by_rule && main.visible_because_used);

    // Eine Regel blendet ein benutztes Modell ebenso wenig aus.
    fixture.apply(&ModelChange::SetRule {
        provider: "a".to_owned(),
        rule: VisibilityRule::Only(vec!["old".to_owned()]),
    })?;
    let shown = view(&fixture.context()?, Some("a"), false).map_err(ctx("Übersicht"))?;
    let main = shown.providers[0]
        .models
        .iter()
        .find(|model| model.target.id == "main")
        .ok_or(TestError::Missing("main"))?;
    assert!(main.hidden_by_rule && main.visible_because_used);
    Ok(())
}

#[test]
fn seen_models_stay_seen_after_another_scan() -> TestResult {
    let fixture = Fixture::new()?;
    let answer = vec![
        reported("main"),
        reported("extra"),
        reported("old"),
        reported("neu"),
    ];
    fixture.apply(&scan("a", answer.clone(), false))?;
    assert_eq!(
        fixture.list("a")?,
        ["main", "extra", "old"],
        "ein Scan erweitert die Zulassungsliste nicht"
    );
    let new = |fixture: &Fixture| -> TestResult<usize> {
        view(&fixture.context()?, Some("a"), true)
            .map(|shown| shown.providers[0].new)
            .map_err(ctx("Übersicht"))
    };
    assert_eq!(new(&fixture)?, 1);
    fixture.apply(&ModelChange::MarkSeen {
        provider: "a".to_owned(),
        models: Vec::new(),
    })?;
    assert_eq!(new(&fixture)?, 0);
    fixture.apply(&scan("a", answer, false))?;
    assert_eq!(new(&fixture)?, 0);
    Ok(())
}

#[test]
fn profile_lists_start_from_the_home_entries() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "model-prefs.toml",
        "version = 1\n[[provider]]\nname = \"a\"\nfavorites = [\"old\"]\n",
    )?;
    fixture.apply(&ModelChange::Favorite {
        target: at("a", "extra"),
        on: true,
    })?;
    let favorites = fixture
        .saved_prefs()?
        .provider("a")
        .and_then(|rules| rules.favorites.clone());
    assert_eq!(favorites, Some(vec!["old".to_owned(), "extra".to_owned()]));
    fixture.apply(&ModelChange::Move {
        target: at("a", "extra"),
        position: 0,
    })?;
    let shown = view(&fixture.context()?, Some("a"), true).map_err(ctx("Übersicht"))?;
    let order: Vec<&str> = shown.providers[0]
        .models
        .iter()
        .map(|model| model.target.id.as_str())
        .collect();
    assert_eq!(order, ["extra", "old", "main"]);
    Ok(())
}

// --- Scan ---------------------------------------------------------------------

#[test]
fn a_scan_keeps_everything_it_was_not_told() -> TestResult {
    let fixture = Fixture::new()?;
    let path = "profiles/default/models/a-extra.toml";
    fixture.write(
        path,
        "# von Hand\nid = \"extra\"\nprovider = \"a\"\nname = \"Mein Name\"\n\
         aliases = [\"kurz\"]\ndefault_reasoning_effort = \"high\"\n\
         # gemessen\ncontext_window = 1000 # Token\nmax_tokens = 500\n\n\
         [capabilities]\nimage_input = false\n",
    )?;
    fixture.prefs("[[model]]\nprovider = \"a\"\nid = \"extra\"\ncontext_window = 2000\n")?;
    let mut extra = reported("extra");
    extra.context_length = Some(8000);
    extra.max_output_tokens = Some(900);
    let answer = vec![reported("main"), extra, reported("old")];
    let planned = fixture.plan(&scan("a", answer.clone(), false))?;
    assert_eq!(
        report(&planned)?.updated,
        [ScanUpdate {
            id: "extra".to_owned(),
            field: "context_window",
            before: Some("1000".to_owned()),
            after: "8000".to_owned(),
        }]
    );
    let prefs = fixture.read("profiles/default/model-prefs.toml")?;
    fixture.apply(&scan("a", answer, false))?;

    let text = fixture.read(path)?;
    for kept in [
        "# von Hand",
        "# gemessen",
        "context_window = 8000 # Token",
        "Mein Name",
        "kurz",
        "\"high\"",
        "max_tokens = 500",
        "image_input = false",
    ] {
        assert!(text.contains(kept), "{kept} fehlt: {text}");
    }
    assert_eq!(fixture.read("profiles/default/model-prefs.toml")?, prefs);
    let context = fixture.context()?;
    let state = State::load(&context).map_err(ctx("Stand"))?;
    assert_eq!(
        state
            .config
            .find_model(&at("a", "extra"))
            .and_then(|model| model.context_window),
        Some(2000)
    );
    Ok(())
}

#[test]
fn missing_information_is_unknown_and_never_a_no() -> TestResult {
    let fixture = Fixture::new()?;
    let mut zero = reported("null");
    zero.context_length = Some(0);
    zero.max_output_tokens = Some(0);
    fixture.apply(&scan("b", vec![reported("solo"), zero], false))?;
    let shown = view(&fixture.context()?, Some("b"), true).map_err(ctx("Übersicht"))?;
    assert_eq!(shown.providers[0].models.len(), 2);
    for model in &shown.providers[0].models {
        assert_eq!(model.context_window, None);
        assert_eq!(model.max_tokens, None);
        assert_eq!(model.image_input, None);
        assert_eq!(model.reasoning, None);
        assert_eq!(model.tool_calling, None);
    }
    Ok(())
}

#[test]
fn filters_and_empty_answers_are_no_evidence() -> TestResult {
    // `free_only` begrenzt nur Neues, nicht den Abgleich.
    let fixture = Fixture::new()?;
    let mut paid = reported("neu-bezahlt");
    paid.input_price_per_mtok = Some(1.0);
    let answer = vec![
        reported("main"),
        reported("extra"),
        reported("old"),
        reported("neu:free"),
        paid,
    ];
    let planned = fixture.plan(&ModelChange::Scan {
        provider: "a".to_owned(),
        reported: answer,
        coverage: ScanCoverage::Complete,
        free_only: true,
        prune: true,
    })?;
    assert_eq!(report(&planned)?.added, ["neu:free"]);
    assert!(report(&planned)?.missing.is_empty());
    assert!(report(&planned)?.pruned.is_empty());

    let planned = fixture.plan(&ModelChange::Scan {
        provider: "a".to_owned(),
        reported: vec![reported("main")],
        coverage: ScanCoverage::Filtered,
        free_only: false,
        prune: true,
    })?;
    assert!(report(&planned)?.missing.is_empty());
    assert!(planned.is_unchanged());

    let before = fixture.snapshot()?;
    fixture.apply(&scan("a", Vec::new(), true))?;
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn an_id_too_long_for_a_file_skips_only_that_model() -> TestResult {
    let fixture = Fixture::new()?;
    // `b@` und `.toml` sind 7 Bytes; `/` wird im Dateinamen zu drei Bytes.
    let longest = "x".repeat(233);
    let too_long = "x".repeat(234);
    let encoded = "/".repeat(80);
    let change = scan(
        "b",
        vec![
            reported("solo"),
            reported(&too_long),
            reported(&encoded),
            reported(&longest),
            reported("neu"),
        ],
        false,
    );
    let planned = fixture.plan(&change)?;
    assert_eq!(report(&planned)?.added, [longest.as_str(), "neu"]);
    let skipped: Vec<&str> = report(&planned)?
        .skipped
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(skipped, [too_long.as_str(), encoded.as_str()]);

    // Der längste zugelassene Name lässt sich mit Sperrdatei auch speichern.
    fixture.apply(&change)?;
    assert!(
        fixture
            .path(&format!("profiles/default/models/b@{longest}.toml"))
            .exists()
    );

    // Ausdrücklich aufgenommen bleibt es ein Fehler.
    let before = fixture.snapshot()?;
    assert!(matches!(
        plan(&fixture.context()?, &add("b", &too_long)),
        Err(OpError::InvalidArguments(_))
    ));
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn pruning_needs_a_request_and_spares_used_models() -> TestResult {
    let fixture = Fixture::new()?;
    let answer = vec![reported("extra")];
    let planned = fixture.plan(&scan("a", answer.clone(), false))?;
    assert_eq!(report(&planned)?.missing, ["main", "old"]);
    assert!(planned.is_unchanged());

    let planned = fixture.plan(&scan("a", answer.clone(), true))?;
    assert_eq!(report(&planned)?.pruned, ["old"]);
    assert_eq!(report(&planned)?.kept_in_use.len(), 1);

    let unknown = plan(
        &context(fixture.bare_services()?)?,
        &scan("a", answer.clone(), true),
    )
    .map_err(ctx("planen"))?;
    assert!(report(&unknown)?.pruned.is_empty());

    fixture.apply(&scan("a", answer, true))?;
    assert_eq!(fixture.list("a")?, ["main", "extra"]);
    assert!(!fixture.path("profiles/default/models/a-old.toml").exists());
    assert!(fixture.path("profiles/default/models/a-main.toml").exists());
    Ok(())
}

// --- Anwenden -------------------------------------------------------------------

#[test]
fn a_change_between_preview_and_apply_is_refused() -> TestResult {
    for (path, text) in [
        (
            "profiles/default/providers/a.toml",
            provider_text("a", &["main", "extra", "old", "fremd"]),
        ),
        (
            "profiles/default/config.toml",
            "default_provider = \"a\"\ndefault_model = \"extra\"\n".to_owned(),
        ),
        (
            "profiles/default/model-prefs.toml",
            "version = 1\n[[provider]]\nname = \"b\"\nfavorites = [\"solo\"]\n".to_owned(),
        ),
    ] {
        let fixture = Fixture::new()?;
        let planned = fixture.plan(&remove("a", "old"))?;
        fixture.write(path, &text)?;
        let before = fixture.snapshot()?;
        assert!(
            matches!(
                apply(&fixture.context()?, &planned),
                Err(OpError::Execution(message)) if message == crate::settings::STALE_CHANGE
            ),
            "{path}"
        );
        assert_eq!(fixture.snapshot()?, before);
    }
    Ok(())
}

#[test]
fn a_held_lock_stops_everything() -> TestResult {
    let fixture = Fixture::new()?;
    let planned = fixture.plan(&remove("a", "old"))?;
    let before = fixture.snapshot()?;
    let _held = ConfigWriter::open_locked(&fixture.path("profiles/default/config.toml"))
        .map_err(ctx("Sperre"))?;
    assert!(matches!(
        apply(&fixture.context()?, &planned),
        Err(OpError::Execution(message)) if message.contains("configuration busy")
    ));
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn a_failure_after_the_first_file_names_both_and_can_be_repeated() -> TestResult {
    let fixture = Fixture::new()?;
    let context = fixture.context()?;
    let planned = plan(&context, &remove("a", "old")).map_err(ctx("planen"))?;
    let mut calls = 0;
    let outcome = commit::apply_with(&context, &planned, &mut |step: &commit::Commit<'_>| {
        calls += 1;
        if calls == 2 {
            Err("Testfehler".to_owned())
        } else {
            step.run()
        }
    });
    let Err(OpError::Execution(message)) = outcome else {
        return Err(TestError::Unexpected("kein Fehler".to_owned()));
    };
    assert_eq!(calls, 2, "nach einem Fehler folgt kein weiterer Versuch");
    let position = |path: &str| message.find(&fixture.path(path).display().to_string());
    let saved = position("profiles/default/providers/a.toml");
    let failed = position("profiles/default/models/a-old.toml");
    let waiting = position("profiles/default/model-prefs.toml");
    assert!(
        saved.is_some() && saved < failed && failed < waiting,
        "{message}"
    );
    assert_eq!(fixture.list("a")?, ["main", "extra"]);

    fixture.apply(&remove("a", "old"))?;
    assert!(!fixture.path("profiles/default/models/a-old.toml").exists());
    assert_eq!(fixture.saved_prefs()?.models.len(), 1);
    Ok(())
}

#[test]
fn broken_preferences_are_never_overwritten() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write(
        "profiles/default/model-prefs.toml",
        "version = 1\nfremdes_feld = true\n",
    )?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &hide("a", "old"))?;
    assert!(matches!(planned.blocked_by[..], [Blocked::Unreadable(_)]));
    Ok(())
}

#[test]
fn the_live_view_follows_and_keeps_other_overrides() -> TestResult {
    let fixture = Fixture::new()?;
    let mut services = fixture.services(Ok(Vec::new()))?;
    let context_before = fixture.context()?;
    let mut started = State::load(&context_before).map_err(ctx("Stand"))?.config;
    started.harness.default_model = Some("nur-im-speicher".to_owned());
    let live: crate::live_config::SharedLiveConfig =
        Arc::new(crate::live_config::LiveConfig::new(Arc::new(started)));
    services.insert(Arc::clone(&live));
    let context = context(services)?;
    let planned = plan(&context, &remove("a", "old")).map_err(ctx("planen"))?;
    apply(&context, &planned).map_err(ctx("anwenden"))?;
    let now = live.current();
    assert!(now.find_model(&at("a", "old")).is_none());
    assert!(
        now.providers
            .get("a")
            .is_some_and(|provider| provider.models == ["main", "extra"])
    );
    assert_eq!(
        now.harness.default_model.as_deref(),
        Some("nur-im-speicher")
    );
    Ok(())
}

// --- TOML -------------------------------------------------------------------------

#[test]
fn edits_keep_siblings_in_both_spellings() -> TestResult {
    let failed = |_: EditError| TestError::Missing("Bearbeitung");
    for text in [
        "internal_models = { explorer = { model = \"x\" }, research = { model = \"y\" } }\n",
        "[internal_models.explorer]\nmodel = \"x\"\n\n# bleibt\n[internal_models.research]\nmodel = \"y\"\n",
    ] {
        let mut document = Document::parse(text).map_err(failed)?;
        let choice =
            toml::Table::from_iter([("model".to_owned(), toml::Value::String("neu".to_owned()))]);
        document
            .set("internal_models.explorer", toml::Value::Table(choice))
            .map_err(failed)?;
        let edited = document.text().map_err(failed)?;
        let table: toml::Table = toml::from_str(&edited).map_err(ctx("lesen"))?;
        let model = |point: &str| table["internal_models"][point]["model"].as_str();
        assert_eq!(model("explorer"), Some("neu"));
        assert_eq!(model("research"), Some("y"));
        assert_eq!(text.contains("# bleibt"), edited.contains("# bleibt"));

        document
            .remove("internal_models.explorer")
            .map_err(failed)?;
        let edited = document.text().map_err(failed)?;
        assert!(!edited.contains("explorer") && edited.contains("research"));
    }
    Ok(())
}

#[test]
fn the_comparison_refuses_any_other_difference() -> TestResult {
    let expected: toml::Table = toml::from_str("a = 1\n[leer]\n").map_err(ctx("lesen"))?;
    let none = BTreeSet::new();
    assert_eq!(check_result("a = 1\n[leer]\n", &expected, &none), Ok(()));
    for manipulated in ["a = 2\n[leer]\n", "a = 1\nb = 1\n[leer]\n", "a = 1\n"] {
        assert_eq!(
            check_result(manipulated, &expected, &none),
            Err(EditError::Mismatch),
            "{manipulated}"
        );
    }
    let emptied = BTreeSet::from(["leer".to_owned()]);
    assert_eq!(check_result("a = 1\n", &expected, &emptied), Ok(()));
    Ok(())
}

// --- Ersatz und Zusammenstellungen --------------------------------------------------

#[test]
fn a_replacement_rewrites_roles_of_the_profile_only() -> TestResult {
    let fixture = Fixture::new()?;
    let config = "profiles/default/config.toml";
    fixture.write(
        config,
        "# Rollen\ndefault_provider = \"a\"\ndefault_model = \"old\"\n\n\
         [internal_models.explorer]\nprovider = \"a\"\nmodel = \"old\"\n",
    )?;
    let change = replace(at("a", "old"), at("b", "solo"));
    let planned = fixture.plan(&change)?;
    assert!(!planned.effects.is_empty());
    fixture.apply(&change)?;
    let text = fixture.read(config)?;
    assert!(text.starts_with("# Rollen\n"), "{text}");
    let table: toml::Table = toml::from_str(&text).map_err(ctx("lesen"))?;
    assert_eq!(table["default_provider"].as_str(), Some("b"));
    assert_eq!(table["default_model"].as_str(), Some("solo"));
    assert_eq!(
        table["internal_models"]["explorer"]["provider"].as_str(),
        Some("b")
    );
    assert!(!fixture.path("profiles/default/models/a-old.toml").exists());

    // Eine Rolle aus Home bleibt und verhindert das Entfernen weiter.
    let fixture = Fixture::new()?;
    fixture.write("config.toml", "[session]\ntitle_model = \"a/old\"\n")?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &change)?;
    assert_eq!(kinds(&planned), ["role"]);
    Ok(())
}

#[test]
fn an_unusable_replacement_is_refused() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.provider("mistral", &[])?;
    fixture.model("mistral", "mistral-ocr-4-0", "")?;
    fixture.write(
        "profiles/default/providers/fremd.toml",
        "name = \"fremd\"\napi = \"openai-chat\"\nbase_url = \"https://f.example.test/v1\"\n",
    )?;
    fixture.model("fremd", "f", "")?;
    let refuse = |replacement: ModelRef| -> TestResult<Vec<Blocked>> {
        let change = replace(at("a", "main"), replacement);
        Ok(fixture
            .refused(fixture.services(Ok(Vec::new()))?, &change)?
            .blocked_by)
    };
    assert!(
        refuse(at("mistral", "mistral-ocr-4-0"))?
            .iter()
            .any(|blocked| matches!(blocked, Blocked::Retired { .. }))
    );
    assert!(refuse(at("fremd", "f"))?.contains(&Blocked::NotLoggedIn("fremd".to_owned())));
    for replacement in [at("a", "main"), at("b", "fehlt"), at("fehlt", "x")] {
        assert!(
            refuse(replacement)?
                .iter()
                .any(|blocked| matches!(blocked, Blocked::Replacement(_)))
        );
    }
    Ok(())
}

#[test]
fn an_unusable_preset_changes_nothing() -> TestResult {
    let preset = |provider: &str, model: &str| {
        format!(
            "[[preset]]\nname = \"p\"\n[preset.values]\ndefault_provider = {provider:?}\n\
             default_model = {model:?}\n"
        )
    };
    let fixture = Fixture::new()?;
    fixture.prefs(&preset("a", "fehlt"))?;
    let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &use_preset("p"))?;
    assert!(matches!(planned.blocked_by[0], Blocked::Preset(_)));

    fixture.write(
        "profiles/default/providers/fremd.toml",
        "name = \"fremd\"\napi = \"openai-chat\"\nbase_url = \"https://f.example.test/v1\"\n",
    )?;
    fixture.model("fremd", "f", "")?;
    fixture.prefs(&preset("fremd", "f"))?;
    fixture.refused(fixture.services(Ok(Vec::new()))?, &use_preset("p"))?;

    fixture.provider("mistral", &[])?;
    fixture.model("mistral", "mistral-ocr-4-0", "")?;
    // Der Name sagt nichts, die Adresse schon.
    fixture.write(
        "profiles/default/providers/claude-api.toml",
        "name = \"claude-api\"\napi = \"openai-chat\"\nbase_url = \"https://api.anthropic.com\"\n\
         auth = \"env:HARW_TEST_UNUSED\"\n",
    )?;
    fixture.model("claude-api", "claude-sonnet-4-5-20250929", "")?;
    for (provider, model) in [
        ("mistral", "mistral-ocr-4-0"),
        ("claude-api", "claude-sonnet-4-5-20250929"),
    ] {
        fixture.prefs(&preset(provider, model))?;
        let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &use_preset("p"))?;
        assert!(
            planned
                .blocked_by
                .iter()
                .any(|blocked| matches!(blocked, Blocked::Retired { .. })),
            "{provider}: {}",
            planned.to_text()
        );
    }
    Ok(())
}

/// Auch ein Verweis, den gerade keine Rolle zeigt, darf nicht abgeschaltet sein.
#[test]
fn a_retired_model_is_refused_wherever_a_preset_stores_it() -> TestResult {
    let retired = at("mistral", "mistral-ocr-4-0");
    let fixture = Fixture::new()?;
    fixture.provider("mistral", &[])?;
    fixture.model("mistral", "mistral-ocr-4-0", "aliases = [\"ocr\"]\n")?;
    let preset = |values: &str| {
        format!(
            "[[preset]]\nname = \"p\"\n[preset.values]\ndefault_provider = \"a\"\n\
             default_model = \"main\"\n{values}"
        )
    };
    let refuse = |case: &str| -> TestResult {
        let planned = fixture.refused(fixture.services(Ok(Vec::new()))?, &use_preset("p"))?;
        assert!(
            planned.blocked_by.iter().any(
                |blocked| matches!(blocked, Blocked::Retired { target, .. } if *target == retired)
            ),
            "{case}: {}",
            planned.to_text()
        );
        Ok(())
    };

    // Alle UIA-Worker haben eine eigene Wahl und verdecken den alten Pin.
    let hidden_pin = "uia_worker_model = \"mistral-ocr-4-0\"\n\
                      \"uia_worker_models.uia_worker\" = \"a/main\"\n\
                      \"uia_worker_models.uia_shell_worker\" = \"a/main\"\n\
                      \"uia_worker_models.uia_writer\" = \"a/main\"\n\
                      \"uia_worker_models.uia_latex_writer\" = \"a/main\"\n\
                      \"uia_worker_models.uia_explorer\" = \"a/main\"\n";
    // Die eigene Wahl der Stelle verdeckt das alte Titelmodell.
    let hidden_title = "\"session.title_model\" = \"mistral/mistral-ocr-4-0\"\n\
                        \"internal_models.session_title\" = \
                        { provider = \"a\", model = \"main\" }\n";
    for values in [
        "\"session.title_model\" = \"mistral/mistral-ocr-4-0\"\n",
        "\"session.title_model\" = \"mistral/ocr\"\n",
        hidden_title,
        hidden_pin,
    ] {
        fixture.prefs(&preset(values))?;
        refuse(values)?;
    }

    // Aus Home geerbt.
    fixture.prefs(&preset(""))?;
    fixture.write(
        "config.toml",
        "[session]\ntitle_model = \"mistral/mistral-ocr-4-0\"\n",
    )?;
    refuse("Home")?;

    // Ein nutzbares Titelmodell in derselben Schreibweise gilt weiter.
    fixture.prefs(&preset("\"session.title_model\" = \"b/solo\"\n"))?;
    let planned = fixture.plan(&use_preset("p"))?;
    assert!(planned.blocked_by.is_empty(), "{}", planned.to_text());
    Ok(())
}

#[test]
fn switching_back_and_forth_restores_the_same_roles() -> TestResult {
    let fixture = Fixture::new()?;
    let config = "profiles/default/config.toml";
    fixture.write(
        "config.toml",
        "uia_provider = \"b\"\nuia_model = \"solo\"\n",
    )?;
    let save = |name: &str| ModelChange::SavePreset {
        name: name.to_owned(),
        label: None,
    };
    fixture.apply(&save("alltag"))?;
    fixture.write(
        config,
        "default_provider = \"b\"\ndefault_model = \"solo\"\n\n\
         [internal_models.explorer]\nprovider = \"a\"\nmodel = \"extra\"\n",
    )?;
    fixture.apply(&save("test"))?;

    let roles = |fixture: &Fixture| -> TestResult<Vec<harw_config::RoleModelRow>> {
        let context = fixture.context()?;
        let state = State::load(&context).map_err(ctx("Stand"))?;
        Ok(harw_config::resolve_role_models(&state.config))
    };
    fixture.apply(&use_preset("test"))?;
    let first = roles(&fixture)?;
    fixture.apply(&use_preset("alltag"))?;
    assert_ne!(roles(&fixture)?, first);
    assert!(!fixture.read(config)?.contains("explorer"));
    fixture.apply(&use_preset("test"))?;
    assert_eq!(roles(&fixture)?, first);

    fixture.apply(&ModelChange::DeletePreset {
        name: "alltag".to_owned(),
    })?;
    let left = fixture.saved_prefs()?;
    assert!(left.preset("alltag").is_none() && left.preset("test").is_some());
    Ok(())
}

// --- Modelltest ---------------------------------------------------------------------

struct FakeTest {
    calls: AtomicUsize,
    seen: Mutex<Option<(ModelRef, u32)>>,
    reply: Result<ModelTestReply, ModelTestFailure>,
}

impl FakeTest {
    fn new(reply: Result<ModelTestReply, ModelTestFailure>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            seen: Mutex::new(None),
            reply,
        })
    }
}

impl ModelTestBackend for FakeTest {
    fn send<'a>(&'a self, call: ModelTestCall<'a>) -> ModelTestFuture<'a> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((call.target.clone(), call.max_output_tokens));
        let reply = self.reply.clone();
        Box::pin(async move { reply })
    }
}

fn test_context(fixture: &Fixture, backend: &Arc<FakeTest>) -> TestResult<OpContext> {
    let mut services = fixture.services(Ok(Vec::new()))?;
    let shared: SharedModelTestBackend = Arc::<FakeTest>::clone(backend);
    services.insert(shared);
    context(services)
}

#[tokio::test]
async fn a_model_test_sends_exactly_one_small_request() -> TestResult {
    let fixture = Fixture::new()?;
    let backend = FakeTest::new(Ok(ModelTestReply {
        usage: TokenUsage {
            input_tokens: 9,
            output_tokens: 16,
            ..TokenUsage::default()
        },
        failure: None,
    }));
    let target = at("a", "main");
    let result = test_model(&test_context(&fixture, &backend)?, &target)
        .await
        .map_err(ctx("testen"))?;
    assert_eq!(result.outcome, Ok(()));
    assert_eq!(
        result.usage,
        Some(ModelTestUsage {
            input: 9,
            output: 16,
            reasoning: None,
            cached: None,
            cache_write: None,
        })
    );
    assert_eq!(backend.calls.load(Ordering::Relaxed), 1);
    let seen = backend
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen, Some((target.clone(), 16)));

    let silent = FakeTest::new(Ok(ModelTestReply::default()));
    let result = test_model(&test_context(&fixture, &silent)?, &target)
        .await
        .map_err(ctx("testen"))?;
    assert_eq!(result.usage, None);

    let failing = FakeTest::new(Err(ModelTestFailure::Timeout));
    let result = test_model(&test_context(&fixture, &failing)?, &target)
        .await
        .map_err(ctx("testen"))?;
    assert_eq!(result.outcome, Err(ModelTestFailure::Timeout));
    assert!(result.to_text().contains("unbekannt"));
    assert_eq!(failing.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn a_model_test_checks_before_sending() -> TestResult {
    let fixture = Fixture::new()?;
    assert!(matches!(
        test_model(&fixture.context()?, &at("a", "main")).await,
        Err(OpError::NotAvailable(_))
    ));
    fixture.provider("mistral", &[])?;
    fixture.model("mistral", "mistral-ocr-4-0", "")?;
    let backend = FakeTest::new(Ok(ModelTestReply::default()));
    let context = test_context(&fixture, &backend)?;
    for target in [at("a", "fehlt"), at("mistral", "mistral-ocr-4-0")] {
        assert!(test_model(&context, &target).await.is_err());
    }
    assert_eq!(backend.calls.load(Ordering::Relaxed), 0);
    assert_eq!(test_target(&context, "a").map_err(ctx("Testmodell"))?, None);
    Ok(())
}

// --- Wer darf ------------------------------------------------------------------------

#[tokio::test]
async fn the_model_itself_can_never_manage_models() -> TestResult {
    let fixture = Fixture::new()?;
    let change = remove("a", "old");
    let planned = fixture.plan(&change)?;
    let before = fixture.snapshot()?;
    for kind in [PrincipalKind::Model, PrincipalKind::Operation] {
        let backend = FakeTest::new(Ok(ModelTestReply::default()));
        let mut services = fixture.services(Ok(Vec::new()))?;
        let shared: SharedModelTestBackend = Arc::<FakeTest>::clone(&backend);
        services.insert(shared);
        services.insert(Principal::trusted_ingress(
            kind,
            "probe",
            IngressSurface::Tui,
            PermissionTier::Owner,
        ));
        let context = context(services)?;
        assert!(matches!(
            plan(&context, &change),
            Err(OpError::NotAvailable(_))
        ));
        assert!(matches!(
            apply(&context, &planned),
            Err(OpError::NotAvailable(_))
        ));
        assert!(matches!(
            view(&context, None, true),
            Err(OpError::NotAvailable(_))
        ));
        assert!(matches!(
            provider_uses(&context, "a"),
            Err(OpError::NotAvailable(_))
        ));
        assert!(matches!(
            test_model(&context, &at("a", "main")).await,
            Err(OpError::NotAvailable(_))
        ));
        assert_eq!(backend.calls.load(Ordering::Relaxed), 0);
    }
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn no_operation_exposes_this_module() -> TestResult {
    let settings = harw_plan::config::PlanToolConfig::enabled_defaults();
    let mut registry = OperationRegistry::new();
    crate::register_all(&mut registry);
    crate::register_plan_tools(&mut registry, &settings);
    crate::register_work_driver_tools(&mut registry, &settings);
    crate::register_intent_cycle_tools(&mut registry, &settings);
    for operation in registry.iter() {
        let name = operation.meta().name;
        assert!(
            !name.contains("model_admin") && !name.contains("model-admin"),
            "{name}"
        );
    }
    let models = registry
        .find_by_command("/models")
        .ok_or(TestError::Missing("/models"))?;
    assert!(
        !models
            .meta()
            .surfaces
            .iter()
            .any(|surface| matches!(surface, Surface::ModelTool { .. }))
    );
    Ok(())
}

#[test]
fn the_overview_names_no_address_or_credential() -> TestResult {
    let fixture = Fixture::new()?;
    let shown = view(&fixture.context()?, None, true).map_err(ctx("Übersicht"))?;
    let text = shown.to_json().to_string();
    for hidden in ["example.test", "HARW_TEST_UNUSED"] {
        assert!(!text.contains(hidden), "{hidden}");
    }
    assert!(
        shown
            .providers
            .iter()
            .flat_map(|provider| &provider.models)
            .flat_map(|model| &model.files)
            .all(|file| file.starts_with(fixture.dir.path()))
    );
    Ok(())
}
