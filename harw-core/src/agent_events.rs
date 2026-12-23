//! Agenten-übergreifender Live-Event-Bus.
//!
//! Jede [`AgentSession`](crate::AgentSession), der ein [`AgentEventHub`]
//! angehängt ist (Wurzel **und** alle Kinder, inklusive UIA-Worker), spiegelt
//! ihre [`TurnEvent`]s mit Absender-Kennung hierher. Dazu kommen
//! Orchestrierungs-Events des Spawners und Usage-Meldungen interner
//! Modell-Aufrufe (Kompaktierung, Titel, Verbindungstest), die sonst nirgends
//! gezählt würden.
//!
//! Der Hub ist ein `tokio::sync::broadcast`: beliebig viele Beobachter (TUI,
//! Web, Telemetrie), Senden blockiert nie, ein zu langsamer Beobachter
//! verliert die ältesten Events (`RecvError::Lagged`) statt den Turn-Loop
//! auszubremsen.

use harw_protocol::{AgentOrchestrationEvent, TurnEvent};
use harw_types::{SessionId, TokenUsage};
use tokio::sync::broadcast;

/// Standard-Kapazität des Broadcast-Puffers (Token-Deltas sind zahlreich).
pub const DEFAULT_AGENT_EVENT_CAPACITY: usize = 8192;

/// Nutzlast eines [`AgentEvent`].
#[derive(Debug, Clone)]
pub enum AgentEventKind {
    /// Ein Turn-Event der Absender-Session.
    Turn(TurnEvent),
    /// Ein Orchestrierungs-Event des Spawners (Admission, Status, Abschluss).
    Orchestration(AgentOrchestrationEvent),
    /// Token-Nutzung eines internen, nicht-Turn-Modellaufrufs.
    InternalUsage {
        /// Zweck, z. B. `compaction`, `title`, `connection_check`.
        purpose: String,
        usage: TokenUsage,
    },
    /// Live-Ereignis eines laufenden Matrix-Spiels (`/matrix`).
    ///
    /// Die Nutzlast ist bewusst untypisiert (`serde_json::Value`), damit
    /// `harw-core` nicht vom Matrix-Crate abhängt; Form typisch
    /// `{"round","kind","audience","from","text"}`. Beobachter (TUI-
    /// Matrix-Ansicht) filtern über `run_id`.
    Matrix {
        /// Kennung des Matrix-Laufs.
        run_id: String,
        /// Ereignis-Nutzlast als JSON.
        event: serde_json::Value,
    },
    /// Eine Wissensfläche wurde geschrieben (`/workbench`, `/kanban`,
    /// `/diary`, `/palace`, `/dream`).
    ///
    /// Reines Invalidierungssignal ohne Inhalt: Beobachter (TUI-Panels)
    /// markieren die betroffene Ansicht als veraltet und laden sie über die
    /// normale, sichtbarkeitsgeprüfte Op neu — das Event selbst trägt nie
    /// Wissensinhalt an der Sichtbarkeitsprüfung vorbei.
    Knowledge {
        /// Betroffene Fläche: `workbench`, `kanban`, `diary`, `palace`
        /// oder `dream`.
        area: String,
        /// Optional die betroffene Einheit (Scope, Karten-, Knoten-,
        /// Berichts-Id bzw. `<agent>/<datum>`).
        id: Option<String>,
    },
}

/// Ein Event mit Absender-Kennung.
#[derive(Debug, Clone)]
pub struct AgentEvent {
    /// Session, die das Event erzeugt hat.
    pub agent: SessionId,
    /// Eltern-Session, falls `agent` ein Kind ist.
    pub parent: Option<SessionId>,
    /// Anzeigename der Rolle (z. B. `explorer`, `uia-worker`, `assistant`).
    pub role: String,
    pub kind: AgentEventKind,
}

/// Geteilter, billig klonbarer Event-Bus.
#[derive(Debug, Clone)]
pub struct AgentEventHub {
    tx: broadcast::Sender<AgentEvent>,
}

impl Default for AgentEventHub {
    fn default() -> Self {
        Self::new(DEFAULT_AGENT_EVENT_CAPACITY)
    }
}

impl AgentEventHub {
    /// Neuer Hub mit gegebener Puffer-Kapazität (mindestens 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Self { tx }
    }

    /// Neuer Beobachter; sieht nur Events ab jetzt.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.tx.subscribe()
    }

    /// Veröffentlicht ein Event (No-op ohne Beobachter).
    pub fn publish(&self, event: AgentEvent) {
        let _ = self.tx.send(event);
    }

    /// Veröffentlicht ein Matrix-Ereignis ([`AgentEventKind::Matrix`]).
    ///
    /// # Description
    /// Bequemlichkeits-Hülle um [`Self::publish`]: `agent` ist die Session,
    /// die den Lauf treibt; die Rolle wird fest als `matrix` gemeldet, ein
    /// Eltern-Verweis entfällt. No-op ohne Beobachter.
    ///
    /// # Arguments
    /// - `agent` (`SessionId`): treibende Session.
    /// - `run_id` (`impl Into<String>`): Kennung des Matrix-Laufs.
    /// - `event` (`serde_json::Value`): Ereignis-Nutzlast.
    pub fn publish_matrix(
        &self,
        agent: SessionId,
        run_id: impl Into<String>,
        event: serde_json::Value,
    ) {
        self.publish(AgentEvent {
            agent,
            parent: None,
            role: "matrix".into(),
            kind: AgentEventKind::Matrix {
                run_id: run_id.into(),
                event,
            },
        });
    }

    /// Veröffentlicht eine Wissensänderung ([`AgentEventKind::Knowledge`]).
    ///
    /// # Description
    /// Bequemlichkeits-Hülle um [`Self::publish`]: `agent` ist die Session,
    /// in der geschrieben wurde; die Rolle wird fest als `knowledge`
    /// gemeldet, ein Eltern-Verweis entfällt. No-op ohne Beobachter.
    ///
    /// # Arguments
    /// - `agent` (`SessionId`): schreibende Session.
    /// - `area` (`impl Into<String>`): Fläche (`workbench`, `kanban`, …).
    /// - `id` (`Option<String>`): betroffene Einheit, falls bekannt.
    pub fn publish_knowledge(&self, agent: SessionId, area: impl Into<String>, id: Option<String>) {
        self.publish(AgentEvent {
            agent,
            parent: None,
            role: "knowledge".into(),
            kind: AgentEventKind::Knowledge {
                area: area.into(),
                id,
            },
        });
    }

    /// Anzahl aktiver Beobachter.
    #[must_use]
    pub fn observer_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// [`crate::child_controller::OrchestrationObserver`], der Orchestrierungs-
/// Events live in einen [`AgentEventHub`] spiegelt und optional an einen
/// weiteren Observer (typisch: den persistierenden StateStore-Observer)
/// weiterreicht.
pub struct HubOrchestrationObserver {
    hub: AgentEventHub,
    next: Option<std::sync::Arc<dyn crate::child_controller::OrchestrationObserver>>,
}

impl HubOrchestrationObserver {
    #[must_use]
    pub fn new(
        hub: AgentEventHub,
        next: Option<std::sync::Arc<dyn crate::child_controller::OrchestrationObserver>>,
    ) -> Self {
        Self { hub, next }
    }
}

impl std::fmt::Debug for HubOrchestrationObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubOrchestrationObserver")
            .field("chained", &self.next.is_some())
            .finish()
    }
}

impl crate::child_controller::OrchestrationObserver for HubOrchestrationObserver {
    fn on_orchestration_event(&self, event: AgentOrchestrationEvent) {
        if self.hub.observer_count() > 0 {
            self.hub.publish(AgentEvent {
                agent: event.child_session_id.clone(),
                parent: Some(event.parent_session_id.clone()),
                role: event.role.clone(),
                kind: AgentEventKind::Orchestration(event.clone()),
            });
        }
        if let Some(next) = &self.next {
            next.on_orchestration_event(event);
        }
    }
}

/// [`crate::ModelProvider`]-Hülle für interne Einmal-Aufrufe (Titel,
/// Verbindungstest …): meldet die Token-Nutzung jeder erfolgreichen Antwort
/// als [`AgentEventKind::InternalUsage`] auf dem Bus, damit auch diese
/// Aufrufe in der Live-Summe auftauchen.
pub struct UsageReportingProvider {
    inner: std::sync::Arc<dyn crate::ModelProvider>,
    hub: AgentEventHub,
    agent: SessionId,
    purpose: String,
}

impl UsageReportingProvider {
    #[must_use]
    pub fn new(
        inner: std::sync::Arc<dyn crate::ModelProvider>,
        hub: AgentEventHub,
        agent: SessionId,
        purpose: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            hub,
            agent,
            purpose: purpose.into(),
        }
    }
}

impl crate::ModelProvider for UsageReportingProvider {
    fn respond<'a>(&'a self, request: crate::ModelRequest) -> crate::ModelFuture<'a> {
        Box::pin(async move {
            let response = self.inner.respond(request).await?;
            self.hub.publish(AgentEvent {
                agent: self.agent.clone(),
                parent: None,
                role: "internal".into(),
                kind: AgentEventKind::InternalUsage {
                    purpose: self.purpose.clone(),
                    usage: response.usage.clone(),
                },
            });
            Ok(response)
        })
    }

    /// Reicht die gepinnte Modell-ID des umhüllten Providers durch.
    ///
    /// # Description
    /// Die Hülle meldet nur die Token-Nutzung und ändert das angesprochene
    /// Modell nicht; ein Pin des inneren Providers bleibt so sichtbar.
    ///
    /// # Returns
    /// `self.inner.pinned_model_id()`.
    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }

    /// Reicht die gepinnte Provider-ID des umhüllten Providers durch.
    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }

    /// Reicht die Drossel-Wartezeit des umhüllten Providers durch; die Hülle
    /// hat keine eigenen Limits.
    fn pacing_wait(&self) -> Option<std::time::Duration> {
        self.inner.pacing_wait()
    }

    /// Reicht die Modellgrenzen des umhüllten Providers durch; die Hülle
    /// ändert das angesprochene Modell nicht.
    fn active_model_limits(&self, session: &SessionId) -> Option<crate::model::ActiveModelLimits> {
        self.inner.active_model_limits(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hub_delivers_to_every_subscriber() -> Result<(), Box<dyn std::error::Error>> {
        let hub = AgentEventHub::new(8);
        let mut a = hub.subscribe();
        let mut b = hub.subscribe();
        let agent = SessionId::try_from_str("s-1")?;
        hub.publish(AgentEvent {
            agent: agent.clone(),
            parent: None,
            role: "assistant".into(),
            kind: AgentEventKind::InternalUsage {
                purpose: "title".into(),
                usage: TokenUsage::default(),
            },
        });
        assert_eq!(a.recv().await?.agent, agent);
        assert_eq!(b.recv().await?.agent, agent);
        assert_eq!(hub.observer_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn usage_reporting_provider_publishes_internal_usage()
    -> Result<(), Box<dyn std::error::Error>> {
        let hub = AgentEventHub::new(4);
        let mut rx = hub.subscribe();
        let provider = UsageReportingProvider::new(
            std::sync::Arc::new(crate::model::EchoModelProvider::new("hi")),
            hub,
            SessionId::try_from_str("s-3")?,
            "title",
        );
        let request = crate::ModelRequest::new(
            harw_extension_api::LoadedInstructions {
                system_prompt: String::new(),
                fragments: Vec::new(),
            },
            Vec::new(),
            crate::ConversationHistory::new(),
            Vec::new(),
        );
        crate::ModelProvider::respond(&provider, request).await?;
        let event = rx.recv().await?;
        assert!(matches!(
            event.kind,
            AgentEventKind::InternalUsage { ref purpose, .. } if purpose == "title"
        ));
        Ok(())
    }

    /// Test-Provider mit fester Drossel-Wartezeit.
    struct PacedProvider {
        echo: crate::model::EchoModelProvider,
        wait: std::time::Duration,
    }

    impl crate::ModelProvider for PacedProvider {
        fn respond<'a>(&'a self, request: crate::ModelRequest) -> crate::ModelFuture<'a> {
            crate::ModelProvider::respond(&self.echo, request)
        }

        fn pacing_wait(&self) -> Option<std::time::Duration> {
            Some(self.wait)
        }
    }

    /// Test-Provider, der Modellgrenzen nur für genau eine Session kennt.
    struct LimitedProvider {
        echo: crate::model::EchoModelProvider,
        session: SessionId,
        limits: crate::model::ActiveModelLimits,
    }

    impl crate::ModelProvider for LimitedProvider {
        fn respond<'a>(&'a self, request: crate::ModelRequest) -> crate::ModelFuture<'a> {
            crate::ModelProvider::respond(&self.echo, request)
        }

        fn active_model_limits(
            &self,
            session: &SessionId,
        ) -> Option<crate::model::ActiveModelLimits> {
            (*session == self.session).then_some(self.limits)
        }
    }

    #[test]
    fn usage_reporting_provider_forwards_active_model_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        let session = SessionId::try_from_str("s-6")?;
        let limits = crate::model::ActiveModelLimits {
            window_tokens: 16_384,
            max_output_tokens: Some(2_048),
            thinking: true,
        };
        let provider = UsageReportingProvider::new(
            std::sync::Arc::new(LimitedProvider {
                echo: crate::model::EchoModelProvider::new("hi"),
                session: session.clone(),
                limits,
            }),
            AgentEventHub::new(4),
            session.clone(),
            "title",
        );
        assert_eq!(
            crate::ModelProvider::active_model_limits(&provider, &session),
            Some(limits)
        );
        let other = SessionId::try_from_str("s-7")?;
        assert_eq!(
            crate::ModelProvider::active_model_limits(&provider, &other),
            None
        );
        Ok(())
    }

    #[test]
    fn usage_reporting_provider_forwards_pacing_wait() -> Result<(), Box<dyn std::error::Error>> {
        let wait = std::time::Duration::from_millis(250);
        let paced = UsageReportingProvider::new(
            std::sync::Arc::new(PacedProvider {
                echo: crate::model::EchoModelProvider::new("hi"),
                wait,
            }),
            AgentEventHub::new(4),
            SessionId::try_from_str("s-4")?,
            "title",
        );
        assert_eq!(crate::ModelProvider::pacing_wait(&paced), Some(wait));
        let unpaced = UsageReportingProvider::new(
            std::sync::Arc::new(crate::model::EchoModelProvider::new("hi")),
            AgentEventHub::new(4),
            SessionId::try_from_str("s-5")?,
            "title",
        );
        assert_eq!(crate::ModelProvider::pacing_wait(&unpaced), None);
        Ok(())
    }

    #[tokio::test]
    async fn publish_knowledge_delivers_area_and_id() -> Result<(), Box<dyn std::error::Error>> {
        let hub = AgentEventHub::new(4);
        let mut rx = hub.subscribe();
        hub.publish_knowledge(
            SessionId::try_from_str("s-5")?,
            "kanban",
            Some("default/card-1".to_owned()),
        );
        let event = rx.recv().await?;
        assert_eq!(event.role, "knowledge");
        assert!(event.parent.is_none());
        match event.kind {
            AgentEventKind::Knowledge { area, id } => {
                assert_eq!(area, "kanban");
                assert_eq!(id.as_deref(), Some("default/card-1"));
            }
            other => return Err(format!("unerwartetes Event: {other:?}").into()),
        }
        Ok(())
    }

    #[tokio::test]
    async fn publish_matrix_delivers_run_id_and_payload() -> Result<(), Box<dyn std::error::Error>>
    {
        let hub = AgentEventHub::new(4);
        let mut rx = hub.subscribe();
        hub.publish_matrix(
            SessionId::try_from_str("s-4")?,
            "run-1",
            serde_json::json!({"round": 1, "kind": "move", "text": "Zug"}),
        );
        let event = rx.recv().await?;
        assert_eq!(event.role, "matrix");
        assert!(event.parent.is_none());
        match event.kind {
            AgentEventKind::Matrix { run_id, event } => {
                assert_eq!(run_id, "run-1");
                assert_eq!(event["kind"], "move");
            }
            other => return Err(format!("unerwartetes Event: {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn publish_without_subscribers_is_a_noop() -> Result<(), Box<dyn std::error::Error>> {
        let hub = AgentEventHub::default();
        hub.publish(AgentEvent {
            agent: SessionId::try_from_str("s-2")?,
            parent: None,
            role: "x".into(),
            kind: AgentEventKind::InternalUsage {
                purpose: "p".into(),
                usage: TokenUsage::default(),
            },
        });
        Ok(())
    }
}
