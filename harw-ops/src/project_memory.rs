//! Projektgedächtnis der Operationen: wohin eine Op Gelerntes schreibt und was
//! sie außer dem eigenen Bestand lesen darf.
//!
//! # Verantwortungsbereich
//! Übersetzt den an die Sitzung gebundenen
//! [`harw_home::ResolvedHomeContext::memory`] in die Regeln der Wissens- und
//! Gedächtnis-Ops:
//! - [`resolve`] ist die Zustandsprüfung. Ein gesperrtes oder nicht
//!   verfügbares Projektgedächtnis ist für Lesen und Schreiben ein Fehler, nie
//!   ein Rückfall auf das normale Gedächtnis.
//! - [`MemoryScope::ensure_learnable`] prüft vor jedem Lernen, dass der Kontext
//!   noch gilt und die Unterhaltung kein freigegebenes Wissen eines anderen
//!   isolierten Projekts enthält.
//! - [`MemoryScope::prepare_part`] legt den Datensatz des eigenen Anteils an,
//!   bevor irgendein Store hineinschreibt.
//! - Die Umrechnungen in die Herkunftstypen von `harw-memory` und
//!   `harw-knowledge` liefern bei fehlender Projektkennung „unbekannt“, nie
//!   „allgemein“.
//!
//! # Fehlertexte
//! Sie nennen weder Projekt- noch Anteilskennungen noch Pfade des Anteils.

use std::path::Path;
use std::sync::Arc;

use harw_home::{
    PartLayout, ProjectMemoryContext, ProjectMemoryError, ProjectMemoryState, ResolvedHomeContext,
};
use harw_knowledge::{KnowledgeOrigin, OriginFilter, OriginProjectId, OriginProjects};
use harw_memory::{Origin, OriginLabel, PartId, PartState, ProjectId, ProjectPartStore};
use harw_operations::{OpContext, OpError};
use harw_session_store::JobStore;

/// Das benutzbare Projektgedächtnis einer Sitzung (gewöhnlich oder isoliert).
#[derive(Clone, Copy)]
pub(crate) struct MemoryScope<'a> {
    home: &'a ResolvedHomeContext,
}

/// Löst das Projektgedächtnis der Sitzung auf.
///
/// # Rückgabe
/// `None`, wenn kein Root-Space gebunden ist.
///
/// # Fehler
/// [`OpError::NotAvailable`], wenn das Projektgedächtnis gesperrt oder nicht
/// verfügbar ist.
pub(crate) fn resolve(ctx: &OpContext) -> Result<Option<MemoryScope<'_>>, OpError> {
    let Some(home) = ctx.service::<Arc<ResolvedHomeContext>>() else {
        return Ok(None);
    };
    require_usable(&home.memory).map_err(unavailable)?;
    Ok(Some(MemoryScope { home }))
}

/// [`resolve`] und [`MemoryScope::ensure_learnable`] für die laufende Sitzung.
///
/// # Fehler
/// Wie die beiden Funktionen.
pub(crate) fn resolve_learnable(ctx: &OpContext) -> Result<Option<MemoryScope<'_>>, OpError> {
    let scope = resolve(ctx)?;
    if let Some(scope) = &scope {
        scope.ensure_learnable(ctx.session_id().as_str())?;
    }
    Ok(scope)
}

/// [`redact_text`] für die Meldung eines Fehlers; die Fehlerart bleibt.
pub(crate) fn redact(ctx: &OpContext, error: OpError) -> OpError {
    match error {
        OpError::InvalidArguments(text) => OpError::InvalidArguments(redact_text(ctx, text)),
        OpError::Execution(text) => OpError::Execution(redact_text(ctx, text)),
        OpError::NotAvailable(text) => OpError::NotAvailable(redact_text(ctx, text)),
    }
}

/// Entfernt den Pfad des eigenen Anteils aus einem Fehlertext; er enthält
/// dessen Kennung. Ohne isoliertes Projekt bleibt der Text unverändert.
pub(crate) fn redact_text(ctx: &OpContext, text: String) -> String {
    match resolve(ctx).ok().flatten().and_then(|scope| scope.layout()) {
        Some(layout) => text.replace(&layout.root.display().to_string(), "<Projektgedächtnis>"),
        None => text,
    }
}

/// Prüft, dass der Zustand ein Schreibziel hat; sonst der Grund.
pub(crate) fn require_usable(memory: &ProjectMemoryContext) -> Result<(), &'static str> {
    let usable = matches!(
        memory.state(),
        ProjectMemoryState::Ordinary | ProjectMemoryState::Isolated
    ) && memory.write_root().is_some();
    if usable {
        Ok(())
    } else {
        Err(memory
            .state()
            .reason()
            .unwrap_or("the project memory cannot be used"))
    }
}

/// Meldung für ein nicht benutzbares Projektgedächtnis.
pub(crate) fn unavailable_text(reason: impl std::fmt::Display) -> String {
    format!("Projektgedächtnis nicht verfügbar: {reason}")
}

fn unavailable(reason: impl std::fmt::Display) -> OpError {
    OpError::NotAvailable(unavailable_text(reason))
}

/// Ablehnung einer Wirkung außerhalb des isolierten Projekts.
///
/// # Argumente
/// - `what` — die abgelehnte Angabe, z. B. `--global`.
pub(crate) fn refuse_isolated(what: &str) -> OpError {
    OpError::InvalidArguments(format!(
        "{what}: dieses Projekt hat ein isoliertes Gedächtnis; globaler Scope, Übernahme und \
         Änderungen an gemeinsamen oder Nutzerdateien sind nicht möglich"
    ))
}

/// Grund einer gescheiterten Neuprüfung ohne die Pfade, die manche Varianten
/// nennen.
fn recheck_reason(error: &ProjectMemoryError) -> String {
    match error {
        ProjectMemoryError::Home(_)
        | ProjectMemoryError::RegistryDamaged { .. }
        | ProjectMemoryError::FolderRefused { .. }
        | ProjectMemoryError::SettingsConflict { .. } => {
            "the project memory cannot be verified".to_owned()
        }
        other => other.to_string(),
    }
}

impl<'a> MemoryScope<'a> {
    /// Der gebundene Root-Space.
    pub(crate) fn home(&self) -> &'a ResolvedHomeContext {
        self.home
    }

    fn memory(&self) -> &'a ProjectMemoryContext {
        &self.home.memory
    }

    /// `true`, wenn das Projekt einen eigenen Anteil hat.
    pub(crate) fn is_isolated(&self) -> bool {
        self.memory().state() == ProjectMemoryState::Isolated
    }

    /// Die Pfade des eigenen Anteils; `None` bei einem gewöhnlichen Projekt.
    pub(crate) fn layout(&self) -> Option<PartLayout> {
        self.memory().part_layout()
    }

    /// Prüft vor einem Schreibvorgang, dass der aufgelöste Kontext noch gilt.
    ///
    /// # Fehler
    /// [`OpError::NotAvailable`] bei jeder Abweichung und jedem Prüffehler.
    pub(crate) fn check_current(&self) -> Result<(), OpError> {
        self.memory().recheck().map_err(|error| {
            OpError::NotAvailable(format!(
                "Projektgedächtnis hat sich geändert, Sitzung neu starten: {}",
                recheck_reason(&error)
            ))
        })
    }

    /// Prüft, dass aus der Sitzung `session_id` gelernt werden darf.
    ///
    /// # Beschreibung
    /// Außer [`Self::check_current`] zählt, ob die Sitzung als Leser eines
    /// fremden Anteils verzeichnet ist: ihre Unterhaltung enthält dann dessen
    /// freigegebenes Wissen, das hier nicht dauerhaft werden darf.
    ///
    /// # Fehler
    /// [`OpError::NotAvailable`], auch wenn die Leser nicht prüfbar sind.
    pub(crate) fn ensure_learnable(&self, session_id: &str) -> Result<(), OpError> {
        self.check_current()?;
        let layout = self.layout();
        let sources = &self.memory().reads().sources;
        // Der Ordner des Profils zählt immer: eine fortgesetzte Unterhaltung
        // bleibt Leser, auch wenn ihre Quelle abgewählt oder nicht mehr
        // freigegeben ist. Ein fehlender Ordner ist eine leere Liste.
        let profile_parts = harw_home::project_parts_dir(&self.home.profile_dir);
        let mut parts_roots: Vec<&Path> = vec![profile_parts.as_path()];
        for part_root in layout
            .iter()
            .map(|layout| layout.root.as_path())
            .chain(sources.iter().map(|source| source.root.as_path()))
        {
            let parts_root = part_root
                .parent()
                .ok_or_else(|| unavailable("the part has no storage folder"))?;
            if !parts_roots.contains(&parts_root) {
                parts_roots.push(parts_root);
            }
        }
        for parts_root in parts_roots {
            let records = ProjectPartStore::new(parts_root).list().map_err(|error| {
                OpError::NotAvailable(format!(
                    "nicht prüfbar, ob diese Unterhaltung freigegebenes Projektwissen enthält: \
                     {error}"
                ))
            })?;
            let is_reader = records
                .iter()
                .flat_map(|record| record.readers())
                .any(|reader| reader.session() == session_id);
            if is_reader {
                return Err(OpError::NotAvailable(
                    "diese Unterhaltung enthält freigegebenes Wissen eines anderen isolierten \
                     Projekts; daraus wird hier nichts gespeichert"
                        .to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Legt den Datensatz des eigenen Anteils an, falls er noch fehlt.
    ///
    /// # Beschreibung
    /// Wiederholbar; bei einem gewöhnlichen Projekt ohne Wirkung. Muss vor jedem
    /// Verzeichnis und jedem Store im Anteil laufen: Inhalte ohne Datensatz
    /// gelten als beschädigt. Ein gelöschter Anteil wird nie wieder in Betrieb
    /// genommen.
    ///
    /// # Fehler
    /// [`OpError::NotAvailable`], wenn der Anteil nicht aktiv, beschädigt oder
    /// nicht anlegbar ist.
    pub(crate) fn prepare_part(&self) -> Result<(), OpError> {
        let Some(layout) = self.layout() else {
            return Ok(());
        };
        let unidentified = || unavailable("the isolated project memory cannot be identified");
        let part = self
            .memory()
            .part()
            .and_then(|part| PartId::parse(part.as_str()).ok())
            .ok_or_else(unidentified)?;
        let project = self.project_id().ok_or_else(unidentified)?;
        let store = ProjectPartStore::new(layout.root.parent().ok_or_else(unidentified)?);
        if store.part_dir(&part) != layout.root {
            return Err(unidentified());
        }
        match store.load(&part).map_err(unavailable)? {
            Some(record) if record.state() == PartState::Active && *record.project() == project => {
                Ok(())
            }
            Some(_) => Err(unavailable("the isolated memory is not active")),
            // Nur ein nie angelegter Anteil: `create` nähme einen gelöschten
            // wieder in Betrieb.
            None => {
                self.check_current()?;
                store
                    .create(&part, &project)
                    .map(|_| ())
                    .map_err(unavailable)
            }
        }
    }

    /// Die Projektkennung, wie `harw-memory` sie führt.
    fn project_id(&self) -> Option<ProjectId> {
        self.memory()
            .project()
            .and_then(|id| ProjectId::parse(id.as_str()).ok())
    }

    /// Herkunft neuer Fakten; `None` (unbekannt) ohne Projektkennung.
    pub(crate) fn fact_origin(&self) -> Option<OriginLabel> {
        self.project_id().map(OriginLabel::Project)
    }

    /// Herkunft neuer Wissensartefakte; unbekannt ohne Projektkennung.
    pub(crate) fn knowledge_origin(&self) -> KnowledgeOrigin {
        knowledge_origin_of(&Origin::Project(self.project_id()))
    }

    /// Was aus einem gemeinsamen Wissensspeicher gezeigt werden darf.
    pub(crate) fn origin_filter(&self) -> OriginFilter {
        let reads = self.memory().reads();
        OriginFilter {
            general: reads.general,
            projects: if reads.project_entries {
                OriginProjects::Any
            } else {
                OriginProjects::None
            },
            unknown: reads.general && reads.include_unknown_origin,
        }
    }

    /// Ob ein Eintrag des gemeinsamen Gedächtnisses gezeigt werden darf. Auch
    /// Projektwissen ohne bekannte Kennung zählt als Projekteintrag.
    pub(crate) fn allows(&self, origin: &Origin) -> bool {
        let reads = self.memory().reads();
        match origin {
            Origin::General => reads.general,
            Origin::Project(_) => reads.project_entries,
            Origin::Unknown => reads.general && reads.include_unknown_origin,
        }
    }

    /// Ob `jobs` diesem Projekt gehört: bei einem isolierten nur das Ledger im
    /// eigenen Anteil.
    pub(crate) fn owns_ledger(&self, jobs: &JobStore) -> bool {
        if self.is_isolated() {
            return self.layout().is_some_and(|layout| jobs.root() == layout.root.join("jobs"));
        }
        jobs.root() == self.home.profile_dir.join("jobs")
    }

    /// Lehnt ein fremdes Job-Ledger ab. Fehlt es ganz, meldet das der Aufrufer
    /// beim Einreihen.
    ///
    /// # Fehler
    /// [`OpError::NotAvailable`].
    pub(crate) fn job_ledger_ok(&self, ctx: &OpContext) -> Result<(), OpError> {
        match ctx.service::<Arc<JobStore>>() {
            Some(jobs) if !self.owns_ledger(jobs) => Err(OpError::NotAvailable(
                "der Job-Store dieser Sitzung gehört nicht zum isolierten Projekt; Gedächtnis-Jobs \
                 sind hier nicht möglich"
                    .to_owned(),
            )),
            _ => Ok(()),
        }
    }
}

/// Übersetzt die Herkunft eines Fakts in die eines Wissensartefakts.
pub(crate) fn knowledge_origin_of(origin: &Origin) -> KnowledgeOrigin {
    match origin {
        Origin::General => KnowledgeOrigin::General,
        Origin::Project(Some(id)) => OriginProjectId::parse(id.as_str())
            .map_or(KnowledgeOrigin::Unknown, KnowledgeOrigin::Project),
        Origin::Project(None) | Origin::Unknown => KnowledgeOrigin::Unknown,
    }
}

/// Ein isoliertes Projekt in einem temporären Root-Space.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::PathBuf;
    use std::sync::Arc;

    use harw_home::project_registry::{
        CreateIsolated, PendingOperation, PolicyChange, SessionInventory, activate_create,
        begin_create, prepare_create, update_policy,
    };
    use harw_home::{
        PartLayout, ProjectKind, ProjectRecord, ProjectRoot, ResolvedHomeContext, UiaPrincipal,
        project_parts_dir,
    };
    use harw_memory::{PartId, ProjectId, ProjectPartStore};
    use harw_operations::OpContext;
    use harw_operations::context::ServiceMap;

    use crate::test_support::{TestError, TestResult, ctx};

    /// Leserechte des isolierten Projekts am gemeinsamen Gedächtnis.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct Reads {
        pub(crate) general: bool,
        pub(crate) unknown: bool,
        pub(crate) projects: bool,
    }

    /// Siehe Modulkopf; alles liegt unter `_dir`.
    pub(crate) struct IsolatedProject {
        _dir: tempfile::TempDir,
        pub(crate) home: PathBuf,
        pub(crate) folder: PathBuf,
        pub(crate) record: ProjectRecord,
        pub(crate) context: Arc<ResolvedHomeContext>,
    }

    fn principal() -> TestResult<UiaPrincipal> {
        UiaPrincipal::profile_root("default").map_err(ctx("principal"))
    }

    impl IsolatedProject {
        pub(crate) fn new(reads: Reads) -> TestResult<Self> {
            let dir = tempfile::tempdir().map_err(ctx("temporary directory"))?;
            let root = std::fs::canonicalize(dir.path()).map_err(ctx("canonical root"))?;
            let home = root.join("state");
            let part_base = home.join("profiles/default");
            let folder = root.join("work/garden");
            std::fs::create_dir_all(&part_base).map_err(ctx("create profile"))?;
            std::fs::create_dir_all(&folder).map_err(ctx("create project folder"))?;
            let request = CreateIsolated {
                folder: folder.clone(),
                name: "Garden".to_owned(),
                request_id: "request-1".to_owned(),
                principal: principal()?,
                read_general: reads.general,
                include_unknown_origin: reads.unknown,
                read_projects: reads.projects,
                released: false,
                part_base: part_base.clone(),
            };
            let begun = begin_create(&home, &request, &SessionInventory::complete(Vec::new()))
                .map_err(ctx("begin create"))?;
            let Some(PendingOperation::Create { operation, .. }) = &begun.pending else {
                return Err(TestError::Missing("open creation"));
            };
            prepare_create(&home, &begun.id, operation).map_err(ctx("prepare create"))?;
            let record =
                activate_create(&home, &begun.id, operation).map_err(ctx("activate create"))?;
            let project = ProjectRoot {
                trust_key: folder.clone(),
                root: folder.clone(),
                kind: ProjectKind::Directory,
            };
            let context = ResolvedHomeContext::new(&home, "default".to_owned(), project)
                .map_err(ctx("bind isolated project"))?;
            Ok(Self {
                _dir: dir,
                home,
                folder,
                record,
                context: Arc::new(context),
            })
        }

        pub(crate) fn profile_dir(&self) -> PathBuf {
            self.home.join("profiles/default")
        }

        pub(crate) fn layout(&self) -> TestResult<PartLayout> {
            self.context
                .memory
                .part_layout()
                .ok_or(TestError::Missing("part layout"))
        }

        pub(crate) fn parts(&self) -> ProjectPartStore {
            ProjectPartStore::new(project_parts_dir(&self.profile_dir()))
        }

        pub(crate) fn part(&self) -> TestResult<PartId> {
            let part = self
                .context
                .memory
                .part()
                .ok_or(TestError::Missing("part id"))?;
            PartId::parse(part.as_str()).map_err(ctx("parse part id"))
        }

        pub(crate) fn project(&self) -> TestResult<ProjectId> {
            ProjectId::parse(self.record.id.as_str()).map_err(ctx("parse project id"))
        }

        /// Services mit gebundenem Root-Space.
        pub(crate) fn services(&self) -> ServiceMap {
            let mut services = ServiceMap::new();
            services.insert(Arc::clone(&self.context));
            services
        }

        pub(crate) fn op_context(&self) -> TestResult<OpContext> {
            crate::knowledge_test_support::op_context(self.services())
        }

        /// Entzieht dem Projekt das Leserecht am allgemeinen Gedächtnis; der
        /// gebundene Kontext ist danach veraltet, falls er es hatte.
        pub(crate) fn withdraw_general(&self) -> TestResult {
            let change = PolicyChange {
                read_general: Some(false),
                ..PolicyChange::default()
            };
            update_policy(
                &self.home,
                &self.record.id,
                &principal()?,
                self.record.revision,
                change,
            )
            .map(|_| ())
            .map_err(ctx("update policy"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{IsolatedProject, Reads};
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn scope(ctx: &OpContext) -> TestResult<MemoryScope<'_>> {
        resolve(ctx)
            .map_err(crate::test_support::ctx("resolve project memory"))?
            .ok_or(TestError::Missing("bound project memory"))
    }

    #[test]
    fn an_unbound_context_has_no_scope() -> TestResult {
        let op = crate::knowledge_test_support::op_context(Default::default())?;
        assert!(resolve(&op).map_err(ctx("resolve"))?.is_none());
        Ok(())
    }

    #[test]
    fn an_ordinary_project_has_no_part_and_no_label() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("temporary directory"))?;
        let home = crate::config_util::test_home_context(dir.path())?;
        let mut services = harw_operations::context::ServiceMap::new();
        services.insert(home);
        let op = crate::knowledge_test_support::op_context(services)?;
        let scope = scope(&op)?;
        assert!(!scope.is_isolated());
        assert!(scope.layout().is_none());
        assert!(scope.fact_origin().is_none());
        assert_eq!(scope.knowledge_origin(), KnowledgeOrigin::Unknown);
        scope.prepare_part().map_err(ctx("prepare ordinary"))?;
        scope
            .ensure_learnable(op.session_id().as_str())
            .map_err(ctx("ordinary is learnable"))
    }

    #[test]
    fn a_part_is_created_once_and_a_deleted_one_is_not_revived() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let op = project.op_context()?;
        let scope = scope(&op)?;
        assert!(scope.is_isolated());
        scope.prepare_part().map_err(ctx("first preparation"))?;
        scope.prepare_part().map_err(ctx("repeated preparation"))?;

        let (parts, part) = (project.parts(), project.part()?);
        parts
            .begin_delete(&part, &project.project()?)
            .map_err(ctx("begin delete"))?;
        assert!(matches!(
            scope.prepare_part(),
            Err(OpError::NotAvailable(_))
        ));
        parts.finish_delete(&part).map_err(ctx("finish delete"))?;
        assert!(matches!(
            scope.prepare_part(),
            Err(OpError::NotAvailable(_))
        ));
        let state = parts
            .load(&part)
            .map_err(ctx("load part"))?
            .map(|record| record.state());
        assert_eq!(state, Some(PartState::Deleted));
        Ok(())
    }

    #[test]
    fn only_an_isolated_project_hides_the_path_of_its_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let root = project.layout()?.root;
        let message = format!("knowledge lock busy: {}/knowledge/x", root.display());
        assert_eq!(
            redact_text(&project.op_context()?, message.clone()),
            "knowledge lock busy: <Projektgedächtnis>/knowledge/x"
        );
        let unbound = crate::knowledge_test_support::op_context(Default::default())?;
        assert_eq!(redact_text(&unbound, message.clone()), message);
        Ok(())
    }

    #[test]
    fn a_reader_of_another_part_may_not_learn() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let op = project.op_context()?;
        let scope = scope(&op)?;
        scope.prepare_part().map_err(ctx("prepare part"))?;
        let session = op.session_id().as_str();
        scope
            .ensure_learnable(session)
            .map_err(ctx("not a reader yet"))?;

        let foreign = PartId::parse(&"a".repeat(64)).map_err(ctx("foreign part"))?;
        let owner = ProjectId::parse(&"b".repeat(32)).map_err(ctx("foreign project"))?;
        let parts = project.parts();
        parts
            .create(&foreign, &owner)
            .map_err(ctx("create foreign part"))?;
        parts
            .record_reader(&foreign, session, &project.project()?)
            .map_err(ctx("record reader"))?;
        assert!(matches!(
            scope.ensure_learnable(session),
            Err(OpError::NotAvailable(_))
        ));
        scope
            .ensure_learnable("another-session")
            .map_err(ctx("other sessions are unaffected"))
    }

    #[test]
    fn a_withdrawn_right_makes_the_context_stale() -> TestResult {
        let project = IsolatedProject::new(Reads {
            general: true,
            ..Reads::default()
        })?;
        let op = project.op_context()?;
        let scope = scope(&op)?;
        scope.check_current().map_err(ctx("fresh context"))?;
        project.withdraw_general()?;
        assert!(matches!(
            scope.check_current(),
            Err(OpError::NotAvailable(_))
        ));
        assert!(scope.prepare_part().is_err());
        Ok(())
    }

    #[test]
    fn missing_ids_and_grants_are_never_general() -> TestResult {
        assert_eq!(
            knowledge_origin_of(&Origin::Project(None)),
            KnowledgeOrigin::Unknown
        );
        assert_eq!(
            knowledge_origin_of(&Origin::Unknown),
            KnowledgeOrigin::Unknown
        );
        let project = IsolatedProject::new(Reads {
            general: true,
            ..Reads::default()
        })?;
        let op = project.op_context()?;
        let scope = scope(&op)?;
        assert!(scope.allows(&Origin::General));
        assert!(!scope.allows(&Origin::Unknown));
        assert!(!scope.allows(&Origin::Project(None)));
        assert_eq!(
            scope.origin_filter(),
            OriginFilter {
                general: true,
                ..OriginFilter::default()
            }
        );
        Ok(())
    }
}
