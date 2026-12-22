//! Gemeinsame Kontext-Helfer der Wissens-Ops (`/workbench`, `/kanban`,
//! `/diary`, `/palace`, `/dream`).
//!
//! # Beschreibung
//! - [`knowledge_store`] löst den Speicher aus dem [`OpContext`] auf; ein
//!   isoliertes Projekt bekommt nur den seines eigenen Anteils.
//!   [`labelled_knowledge_store`] ist die Variante der Workbench, die neuen
//!   Einträgen auch im gewöhnlichen Projekt die Projektherkunft gibt.
//! - [`KnowledgeCaller`] bündelt, *wer* schreibt ([`caller_agent`]), *mit
//!   welcher Sicht* gelesen wird ([`viewer_scope`]) und — falls die Montage
//!   sie vorgibt — die vertrauenswürdige [`CallerIdentity`]; abgeleitet aus
//!   dem echten [`Principal`] im Kontext statt fest verdrahtet `OperatorOnly`.
//! - [`KnowledgeCaller::query`] baut die [`RecallQuery`] des Aufrufers: mit
//!   Sicht und, wenn vorhanden, gebundener Identität. Lese-Ops bauen ihre
//!   Anfragen ausschließlich darüber.
//! - [`publish_knowledge`] meldet einen Schreibvorgang als
//!   `AgentEventKind::Knowledge` über den `AgentEventHub`, falls der Kontext
//!   einen trägt (wie der Matrix-Runner, `crate::matrix::runner::EventSink`).
//! - [`map_knowledge_error`] übersetzt [`KnowledgeError`] in [`OpError`].
//!
//! # Sichtregel
//! | Principal | Sicht | Identität |
//! |---|---|---|
//! | keiner im Kontext (Tests, Alt-Montagen) | `OperatorOnly` | Dienst `Arc<CallerIdentity>`, sonst keine |
//! | `Human` (TUI, CLI, Web) | `OperatorOnly` | Dienst `Arc<CallerIdentity>`, sonst keine |
//! | `Channel` (MCP-Client, Job im Auftrag eines Operators, Telegram) | `OperatorOnly` | Dienst `Arc<CallerIdentity>`, sonst keine |
//! | `Model`, `Operation` (Agent, Kind-Agent, Gateway-Traum) | `SelfOnly` | Dienst `Arc<CallerIdentity>`, sonst keine |
//! | [`KnowledgeCaller::operator`] (reine Kerne, Tests) | `OperatorOnly` | Operator-Identität des Autors |
//!
//! Die Identität kommt ausschließlich aus dem Dienst, den die Montage
//! (Admission) in den Kontext legt — nie aus Agent-Eingaben. Fehlt sie, bleibt
//! es bei der Skopus-Heuristik von `VisibilityScope::visible_to_caller`.
//!
//! Kanäle sind menschliche Operatoren hinter einer Transportfläche; ihre
//! Befugnis begrenzt bereits die `permission`-Stufe der Op (Telegram ist
//! `Observer` und erreicht keine Wissens-Op). Ein Agent sieht mit
//! `SelfOnly` ohne Identität fail-closed nichts, was
//! `VisibilityScope::visible_to_caller` nicht beweisen kann; mit gebundener
//! Identität entscheidet `harw_knowledge::artifact::artifact_visible` (eigene
//! Einträge, Nachfahren-Bäume, erteilte Rollen) — Geschwister sehen einander
//! nie.

use std::sync::Arc;

use harw_core::agent_events::AgentEventHub;
use harw_knowledge::artifact::RecallQuery;
use harw_knowledge::caller_identity::CallerIdentity;
use harw_knowledge::{AgentId, KnowledgeError, KnowledgeOrigin, KnowledgeStore, VisibilityScope};
use harw_operations::{OpContext, OpError};
use harw_types::{Principal, PrincipalKind};

use crate::project_memory;

/// Fläche `/workbench` im Knowledge-Event.
pub const AREA_WORKBENCH: &str = "workbench";
/// Fläche `/kanban` im Knowledge-Event.
pub const AREA_KANBAN: &str = "kanban";
/// Fläche `/diary` im Knowledge-Event.
pub const AREA_DIARY: &str = "diary";
/// Fläche `/palace` im Knowledge-Event.
pub const AREA_PALACE: &str = "palace";
/// Fläche `/dream` im Knowledge-Event.
pub const AREA_DREAM: &str = "dream";

/// Löst `Arc<KnowledgeStore>` aus dem Kontext auf.
///
/// # Beschreibung
/// Ohne gebundenen Root-Space und im gewöhnlichen Projekt ist es unverändert
/// der eingetragene Speicher. Ein isoliertes Projekt bekommt immer den seines
/// Anteils, auch wenn der eingetragene der des Profils ist; neue Artefakte
/// tragen dort die Projektherkunft.
///
/// # Fehler
/// [`OpError::NotAvailable`], wenn die Fläche keinen Speicher trägt oder das
/// Projektgedächtnis gesperrt, geändert oder nicht verfügbar ist.
pub fn knowledge_store(ctx: &OpContext) -> Result<Arc<KnowledgeStore>, OpError> {
    let injected = ctx
        .service::<Arc<KnowledgeStore>>()
        .cloned()
        .ok_or_else(|| OpError::NotAvailable("kein Knowledge-Store im Kontext".to_owned()))?;
    let Some(scope) = project_memory::resolve(ctx)? else {
        return Ok(injected);
    };
    scope.check_current()?;
    let Some(layout) = scope.layout() else {
        return Ok(injected);
    };
    scope.prepare_part()?;
    let own = if injected.root() == layout.knowledge {
        KnowledgeStore::clone(&injected)
    } else {
        KnowledgeStore::new(&layout.knowledge)
    };
    Ok(Arc::new(own.with_write_origin(scope.knowledge_origin())))
}

/// Wie [`knowledge_store`], im gewöhnlichen Projekt mit Kennung aber zusätzlich
/// an die Projektherkunft gebunden.
///
/// Nur für Schreibvorgänge, die nachweislich Projektinhalt sind (Workbench);
/// alles andere bleibt ohne Beleg unbekannt.
///
/// # Fehler
/// Wie [`knowledge_store`].
pub(crate) fn labelled_knowledge_store(ctx: &OpContext) -> Result<Arc<KnowledgeStore>, OpError> {
    let store = knowledge_store(ctx)?;
    match project_memory::resolve(ctx)?.map(|scope| scope.knowledge_origin()) {
        Some(origin @ KnowledgeOrigin::Project(_)) => Ok(Arc::new(
            KnowledgeStore::clone(&store).with_write_origin(origin),
        )),
        _ => Ok(store),
    }
}

/// Aufrufer einer Wissens-Op: Autor-Identität, Lesesicht und optional die
/// vertrauenswürdige [`CallerIdentity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeCaller {
    /// Identität, unter der geschrieben wird (Pfadkomponente-sicher).
    pub agent: AgentId,
    /// Sicht für `VisibilityScope::visible_to_caller`.
    pub viewer: VisibilityScope,
    /// Von der Montage vorgegebene Identität (Rolle, Vorfahren, Operator-Flag)
    /// für identitätsgebundenes Recall; `None` = Skopus-Heuristik wie bisher.
    pub identity: Option<CallerIdentity>,
}

impl KnowledgeCaller {
    /// Ein Operator mit Autor `agent` (Sicht `OperatorOnly`, Operator-Identität).
    #[must_use]
    pub fn operator(agent: AgentId) -> Self {
        let identity = CallerIdentity::new(agent.clone()).as_operator();
        Self {
            agent,
            viewer: VisibilityScope::OperatorOnly,
            identity: Some(identity),
        }
    }

    /// Leitet den Aufrufer aus dem Principal im Kontext ab (siehe Moduldoku).
    ///
    /// Die Identität stammt aus dem Dienst `Arc<CallerIdentity>`; ohne diesen
    /// Dienst bleibt sie `None`.
    #[must_use]
    pub fn from_context(ctx: &OpContext) -> Self {
        let principal = ctx.service::<Principal>();
        Self {
            agent: agent_id_for(principal),
            viewer: viewer_scope(principal),
            identity: ctx
                .service::<Arc<CallerIdentity>>()
                .map(|identity| (**identity).clone()),
        }
    }

    /// `true`, wenn der Aufrufer ein Artefakt mit Sichtbarkeit `scope` lesen
    /// darf.
    #[must_use]
    pub fn can_read(&self, scope: &VisibilityScope) -> bool {
        scope.visible_to_caller(&self.viewer)
    }

    /// Baut die [`RecallQuery`] dieses Aufrufers: Text und Lesesicht, plus die
    /// gebundene Identität, falls vorhanden (identitätsbasierte Sichtbarkeit
    /// statt Skopus-Heuristik). Alle übrigen Schranken bleiben die Standardwerte
    /// von [`RecallQuery::new`].
    #[must_use]
    pub fn query(&self, text: impl Into<String>) -> RecallQuery {
        let query = RecallQuery::new(text, self.viewer.clone());
        match &self.identity {
            Some(identity) => query.with_caller_identity(identity.clone()),
            None => query,
        }
    }
}

/// Die Lesesicht eines Principals (Tabelle in der Moduldoku).
#[must_use]
pub fn viewer_scope(principal: Option<&Principal>) -> VisibilityScope {
    match principal.map(Principal::kind) {
        None | Some(PrincipalKind::Human | PrincipalKind::Channel) => VisibilityScope::OperatorOnly,
        Some(PrincipalKind::Model | PrincipalKind::Operation) => VisibilityScope::SelfOnly,
    }
}

/// Die Identität, unter der eine Wissens-Op schreibt: die Principal-Id,
/// sonst `operator`.
///
/// Pfadtrenner und Steuerzeichen werden durch `-` ersetzt, weil die Id als
/// Pfadkomponente dient (`diary/<agent-id>/…`).
#[must_use]
pub fn caller_agent(ctx: &OpContext) -> AgentId {
    agent_id_for(ctx.service::<Principal>())
}

fn agent_id_for(principal: Option<&Principal>) -> AgentId {
    let raw = principal
        .map(|principal| principal.id().to_owned())
        .filter(|id| !id.trim().is_empty() && id != "." && id != "..")
        .unwrap_or_else(|| "operator".to_owned());
    let safe: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    AgentId::new(safe)
}

/// Meldet einen Schreibvorgang auf einer Wissensfläche über den
/// `AgentEventHub` im Kontext; ohne Hub ein No-op.
///
/// # Argumente
/// - `area` — eine der `AREA_*`-Konstanten.
/// - `id` — betroffene Einheit, falls bekannt.
pub fn publish_knowledge(ctx: &OpContext, area: &str, id: Option<String>) {
    if let Some(hub) = ctx.service::<Arc<AgentEventHub>>() {
        hub.publish_knowledge(ctx.session_id().clone(), area, id);
    }
}

/// Übersetzt [`KnowledgeError`] in [`OpError`]: Eingabe-/Zustandsfehler
/// werden [`OpError::InvalidArguments`], alles andere [`OpError::Execution`].
#[must_use]
pub fn map_knowledge_error(error: KnowledgeError) -> OpError {
    let caller_error = match &error {
        KnowledgeError::Io(io) => io.kind() == std::io::ErrorKind::InvalidInput,
        KnowledgeError::ArtifactNotFound(_)
        | KnowledgeError::IllegalTransition { .. }
        | KnowledgeError::ArchiveBlockedByChildren { .. }
        | KnowledgeError::ClaimRequiresApproval { .. }
        | KnowledgeError::PromotionNotReviewed { .. }
        | KnowledgeError::VisibilityDenied { .. }
        | KnowledgeError::RecallBoundExceeded { .. } => true,
        _ => false,
    };
    if caller_error {
        OpError::InvalidArguments(error.to_string())
    } else {
        OpError::Execution(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{KnowledgeCaller, knowledge_store, labelled_knowledge_store, viewer_scope};
    use crate::knowledge_test_support::{op_context, temporary_store};
    use crate::project_memory::fixture::{IsolatedProject, Reads};
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_knowledge::caller_identity::CallerIdentity;
    use harw_knowledge::{AgentId, KnowledgeOrigin, KnowledgeStore, VisibilityScope};
    use harw_operations::OpError;
    use harw_operations::context::ServiceMap;
    use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};
    use std::sync::Arc;

    fn principal(kind: PrincipalKind) -> Principal {
        Principal::trusted_ingress(kind, "p", IngressSurface::Tui, PermissionTier::Operator)
    }

    #[test]
    fn humans_and_channels_read_as_operator_agents_fail_closed() {
        assert_eq!(viewer_scope(None), VisibilityScope::OperatorOnly);
        for kind in [PrincipalKind::Human, PrincipalKind::Channel] {
            assert_eq!(
                viewer_scope(Some(&principal(kind))),
                VisibilityScope::OperatorOnly
            );
        }
        for kind in [PrincipalKind::Model, PrincipalKind::Operation] {
            assert_eq!(
                viewer_scope(Some(&principal(kind))),
                VisibilityScope::SelfOnly
            );
        }
    }

    #[test]
    fn an_isolated_project_uses_the_store_of_its_part() -> TestResult {
        let project = IsolatedProject::new(Reads::default())?;
        let profile = harw_home::knowledge_dir(&project.profile_dir());
        let mut services = project.services();
        services.insert(Arc::new(KnowledgeStore::new(&profile)));
        let op = op_context(services)?;
        for store in [knowledge_store(&op), labelled_knowledge_store(&op)] {
            let store = store.map_err(ctx("isolated store"))?;
            assert_eq!(store.root(), project.layout()?.knowledge);
            assert!(matches!(store.write_origin(), KnowledgeOrigin::Project(_)));
        }
        assert!(!profile.exists());

        // Ohne eingetragenen Speicher bleibt die Fläche ohne Speicher.
        assert!(matches!(
            knowledge_store(&project.op_context()?),
            Err(OpError::NotAvailable(_))
        ));
        Ok(())
    }

    #[test]
    fn an_ordinary_project_keeps_the_injected_store() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("temporary directory"))?;
        let injected = Arc::new(temporary_store("common-ordinary")?);
        let mut services = ServiceMap::new();
        services.insert(crate::config_util::test_home_context(dir.path())?);
        services.insert(Arc::clone(&injected));
        let op = op_context(services)?;
        let store = knowledge_store(&op).map_err(ctx("ordinary store"))?;
        assert!(Arc::ptr_eq(&store, &injected));
        // Ohne Projektkennung gibt es auch hier nichts zu belegen.
        let labelled = labelled_knowledge_store(&op).map_err(ctx("labelled store"))?;
        assert!(Arc::ptr_eq(&labelled, &injected));

        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&injected));
        let unbound = knowledge_store(&op_context(services)?).map_err(ctx("unbound store"))?;
        assert!(Arc::ptr_eq(&unbound, &injected));
        std::fs::remove_dir_all(injected.root()).ok();
        Ok(())
    }

    #[test]
    fn an_agent_caller_cannot_read_operator_only_artifacts() {
        let agent = KnowledgeCaller {
            agent: AgentId::new("root-explorer"),
            viewer: VisibilityScope::SelfOnly,
            identity: None,
        };
        assert!(!agent.can_read(&VisibilityScope::OperatorOnly));
        let operator = KnowledgeCaller::operator(AgentId::new("operator"));
        assert!(operator.can_read(&VisibilityScope::OperatorOnly));
    }

    #[test]
    fn caller_with_identity_builds_identity_bound_query() -> TestResult {
        // Agent mit gebundener Identität: Anfrage trägt Sicht und Identität.
        let identity = CallerIdentity::new(AgentId::new("explorer"))
            .with_ancestors(vec![AgentId::new("orchestrator")]);
        let agent = KnowledgeCaller {
            agent: AgentId::new("explorer"),
            viewer: VisibilityScope::SelfOnly,
            identity: Some(identity.clone()),
        };
        let query = agent.query("canary");
        assert_eq!(query.text, "canary");
        assert_eq!(query.caller_scope, VisibilityScope::SelfOnly);
        assert_eq!(query.caller_identity, Some(identity));

        // Operator: Operator-Identität des Autors, Sicht `OperatorOnly`.
        let operator = KnowledgeCaller::operator(AgentId::new("operator"));
        let operator_query = operator.query(String::new());
        assert_eq!(operator_query.caller_scope, VisibilityScope::OperatorOnly);
        let operator_identity = operator_query
            .caller_identity
            .ok_or(TestError::Missing("operator identity"))?;
        assert!(operator_identity.operator);
        assert_eq!(operator_identity.agent_id, AgentId::new("operator"));

        // Ohne Identität bleibt es bei der Skopus-Heuristik.
        let legacy = KnowledgeCaller {
            agent: AgentId::new("operator"),
            viewer: VisibilityScope::OperatorOnly,
            identity: None,
        };
        assert!(legacy.query("x").caller_identity.is_none());
        Ok(())
    }
}
