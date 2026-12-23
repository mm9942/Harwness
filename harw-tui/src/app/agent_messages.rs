//! Kind-Meldungen an die UIA in der TUI (Runde 5, Teil M).
//!
//! # Verantwortungsbereich
//! Ein Kind der UIA-Wurzel (typisch der Root-Orchestrator im Hintergrund)
//! meldet sich über `parent.message`. Der Spawner legt die Meldung im
//! Eingang der Wurzel ab (`harw_core::ChildComms::take_parent_messages`);
//! diese Datei holt sie in der Ereignisschleife ab:
//! - eine Zeile im Verlauf („root-orchestrator › …", bei Fragen mit
//!   „Frage:"),
//! - die Meldung als Kontext für den nächsten UIA-Turn und — ist die UIA im
//!   Leerlauf — ein Auto-Turn über denselben Mechanismus wie die
//!   Hintergrund-Benachrichtigungen (`background_agents`).
//!
//! - Runde 7, Teil B6: eine Meldung eines Kindes, dessen Lauf beim Abholen
//!   schon beendet ist (Journal geschlossen), ist veraltet — der Endbericht
//!   ist maßgeblich. Sie wird mit „(veraltet – Lauf bereits beendet)“
//!   gekennzeichnet, löst keinen Auto-Turn aus, und eine Frage verlangt
//!   keine Antwort mehr.
//! - Eine Bitte um ein befristetes Recht erscheint ungekürzt in der Sprache
//!   der Oberfläche. [`refresh_grants`] führt die geltenden Rechte und
//!   offenen Bitten im Agenten-Monitor nach (reine Anzeige).
//!
//! # Nebenläufigkeit
//! Läuft auf dem Thread der Ereignisschleife; liest nur kurz den Eingang des
//! Spawners.

use std::time::Instant;

use harw_config::UiLanguage;
use harw_core::{ParentMessage, ParentMessageKind};
use harw_extension_api::{GrantSummary, RightRequestState};

use super::background_agents::observe_background_notice;
use super::{ChatApp, Role};
use crate::sanitize::sanitize_inline;

/// Holt die Kind-Meldungen an die Wurzel ab, zeigt je Meldung eine Zeile
/// und reiht sie für den nächsten UIA-Turn ein (mit Auto-Turn im Leerlauf).
///
/// # Returns
/// `true`, wenn neue Meldungen abgeholt wurden oder sich die angezeigten
/// befristeten Rechte und Bitten änderten (neu zeichnen).
pub(crate) fn collect_parent_messages(app: &mut ChatApp) -> bool {
    let Some(spawner) = app.managed_spawner().cloned() else {
        return false;
    };
    let mut any = refresh_grants(app);
    let comms = spawner.child_comms();
    let messages = comms.peek_parent_messages(app.session_id());
    for message in messages {
        // Runde 7, Teil B6: Lauf schon beendet → veraltet. Ein bereits
        // verdrängtes Journal (unbekannt) gilt nicht als veraltet.
        let stale = comms.parent_message_is_stale(&message);
        let Some(record) = message.record() else {
            continue;
        };
        if !observe_background_notice(app, record, !stale) {
            continue;
        }
        any = true;
        tracing::info!(
            child = %message.child,
            kind = message.kind.as_str(),
            stale,
            "tui.parent_message.received"
        );
        let line = shown_line(app.language, &message);
        if stale {
            app.push_line(Role::System, format!("{STALE_MARK} {line}"));
        } else {
            app.push_line(Role::System, line);
        }
        // Runde 6, Teil C: die volle Meldung (nicht nur der Anzeigeauszug)
        // als Agenten-Eintrag in den Export.
        super::export_capture::export_agent_event(
            app,
            crate::export::ExportAgentEntry {
                agent_id: message.child.as_str().to_owned(),
                role: Some(message.role.clone()),
                parent_id: Some(message.parent.as_str().to_owned()),
                status: Some(format!("parent.message:{}", message.kind.as_str())),
                summary: Some(message.text.clone()),
            },
        );
        app.monitoring.recency.push(crate::recency::RecencyEntry {
            child: message.child.as_str().to_owned(),
            role: message.role.clone(),
            text: message.text.clone(),
        });
        // Info-Zwischenstände des Kindes zusätzlich für die Statuszeile
        // merken (30s-Fenster, siehe `ChatApp::note_child_info`).
        if matches!(message.kind, ParentMessageKind::Info) {
            app.note_child_info(message.child.as_str().to_owned(), message.text.clone());
        }
    }
    any
}

/// Führt die geltenden befristeten Rechte und die offenen Bitten unter der
/// Wurzel im Agenten-Monitor nach. Für den Leerlauf-Takt
/// ([`collect_parent_messages`]) und den Takt während eines Turns
/// (`ChatApp::drain_agent_events`), denn `agent.grant` läuft selbst in einem.
///
/// # Returns
/// `true`, wenn sich Sichtbares änderte; ohne Spawner oder ohne Rechte und
/// Bitten `false`.
pub(crate) fn refresh_grants(app: &mut ChatApp) -> bool {
    use harw_extension_api::AgentSpawner as _;

    let Some(spawner) = app.managed_spawner().cloned() else {
        return false;
    };
    let view = spawner.grant_view(app.session_id());
    // Schlüssel: der Agent, dessen Detailansicht den Eintrag zeigt.
    let mut rights: Vec<(String, GrantSummary)> = view
        .rights
        .into_iter()
        .map(|right| (right.receiver.as_str().to_owned(), right))
        .collect();
    if !rights.is_empty() {
        // Die Sicht der Wurzel kennzeichnet die Orchestratoren auf dem Weg
        // zum Empfänger nie; das weiß nur deren eigene Sicht.
        for agent in app.monitoring.agent_monitor.active_sessions() {
            rights.extend(
                spawner
                    .grant_view(&agent)
                    .rights
                    .into_iter()
                    .filter(|right| right.in_transit)
                    .map(|right| (agent.as_str().to_owned(), right)),
            );
        }
    }
    let mut requests = view.requests;
    requests.retain(|request| request.state == RightRequestState::Open);
    app.monitoring
        .agent_monitor
        .set_grants(rights, requests, Instant::now())
}

/// Die Verlaufszeile einer Meldung: eine Bitte um ein befristetes Recht
/// übersetzt und ungekürzt, jede andere wie im Kern.
fn shown_line(language: UiLanguage, message: &ParentMessage) -> String {
    match message.kind {
        ParentMessageKind::RightRequest => right_request_line(
            language,
            &message.role,
            message.request_id.as_deref(),
            &message.text,
        ),
        ParentMessageKind::Info | ParentMessageKind::Question => message.display_line(),
    }
}

/// Zeile einer Bitte um ein befristetes Recht. Eine fehlende Kennung steht
/// als „?“; die Länge begrenzt bereits der Kern.
fn right_request_line(language: UiLanguage, role: &str, id: Option<&str>, text: &str) -> String {
    crate::i18n::tr_args_for(
        language,
        "agents.right_request_message",
        "{role} › Asks for a temporary right ({id}): {text}",
        &[
            ("role", &sanitize_inline(role)),
            ("id", &sanitize_inline(id.unwrap_or("?"))),
            ("text", &sanitize_inline(text)),
        ],
    )
}

/// Kennzeichnung veralteter Kind-Meldungen (Runde 7, Teil B6).
const STALE_MARK: &str = "(veraltet – Lauf bereits beendet)";

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use harw_authority::{
        Permission, PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    use harw_core::{ChildLimits, ManagedAgentSpawner, SessionManager};
    use harw_types::{SessionId, TenantId, WorkspaceId};

    use super::{collect_parent_messages, refresh_grants, right_request_line};
    use crate::app::ChatApp;
    use crate::app::background_agents::take_auto_turn;
    use crate::test_support::{TestError, TestResult, ctx};

    fn app_with_spawner(root: &SessionId) -> TestResult<(ChatApp, Arc<ManagedAgentSpawner>)> {
        let dir = std::env::temp_dir().join(format!(
            "harw-tui-parent-message-{}-{}",
            std::process::id(),
            SessionId::new()
        ));
        std::fs::create_dir_all(dir.join("workspace")).map_err(ctx("temp workspace dir"))?;
        let registry = WorkspaceRegistry::build(
            &dir,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("tui-parent-message"),
                workspace: WorkspaceId::from_str("workspace"),
                root: PathBuf::from("workspace"),
            }],
        )
        .map_err(ctx("workspace registry build"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("tui-parent-message"),
                &WorkspaceId::from_str("workspace"),
            )
            .map_err(ctx("resolve workspace binding"))?;
        let sandbox = SandboxSpec::from_resolved(
            binding,
            PermissionSet::from_policy([Permission::ReadWorkspace]),
        );
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let spawner = Arc::new(ManagedAgentSpawner::new(
            Arc::new(Mutex::new(SessionManager::new(events))),
            ChildLimits::conservative(),
        ));
        let app = ChatApp::new(Vec::new(), sandbox, root.clone())
            .with_managed_spawner(Some(Arc::clone(&spawner)));
        Ok((app, spawner))
    }

    /// Die Bitte um ein Recht nennt Rolle und Kennung, wird nicht gekürzt und
    /// bleibt eine Zeile.
    #[test]
    fn a_right_request_line_is_whole_and_stays_on_one_line() {
        use harw_config::UiLanguage;

        let text = format!("{}\nfinal-word", "needs shell.exec ".repeat(30));
        assert!(text.chars().count() > 300);
        let line = right_request_line(
            UiLanguage::English,
            "research-orchestrator",
            Some("request-7"),
            &text,
        );
        assert!(line.contains("research-orchestrator"), "{line}");
        assert!(line.contains("request-7"), "{line}");
        assert!(line.ends_with("final-word"), "{line}");
        assert!(!line.contains('\n'), "{line}");
        let unknown = right_request_line(UiLanguage::English, "role", None, "text");
        assert!(unknown.contains("(?)"), "{unknown}");
    }

    #[test]
    fn refresh_grants_without_rights_changes_nothing() -> TestResult {
        let root = SessionId::new();
        let (mut app, _spawner) = app_with_spawner(&root)?;
        assert!(!refresh_grants(&mut app));
        assert!(!refresh_grants(&mut app));
        Ok(())
    }

    /// `parent.message {kind: "info"}` erscheint beim Elternteil (UIA) als
    /// Zeile und geht dem nächsten Turn als Kontext voran; im Leerlauf
    /// startet sie einen Auto-Turn.
    #[test]
    fn an_info_message_appears_at_the_uia_and_joins_the_next_turn() -> TestResult {
        let root = SessionId::new();
        let (mut app, spawner) = app_with_spawner(&root)?;
        let child = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&child, &root, "root-orchestrator", Some("Umsetzen"));
        comms
            .post_info(
                &child,
                &root,
                "root-orchestrator",
                "Tests laufen, 3 von 5 Dateien fertig",
                Instant::now(),
            )
            .map_err(TestError::Unexpected)?;
        let cells_before = app.cells_len();
        assert!(collect_parent_messages(&mut app));
        assert_eq!(app.cells_len(), cells_before + 1, "eine Zeile im Verlauf");
        assert!(!collect_parent_messages(&mut app), "nur einmal zugestellt");
        assert!(take_auto_turn(&mut app));
        assert!(!take_auto_turn(&mut app));
        let notices = comms.pending_results(&root);
        assert!(notices[0].body().contains("3 von 5 Dateien"));
        // Runde 6, Teil C: die Meldung steht als Agenten-Eintrag im Export.
        assert!(
            app.session_ui.export_entries.iter().any(|entry| matches!(
                entry,
                crate::export::ExportEntry::Agent(agent)
                    if agent.summary.as_deref() == Some("Tests laufen, 3 von 5 Dateien fertig")
                        && agent.status.as_deref() == Some("parent.message:info")
            )),
            "parent.message fehlt im Export"
        );
        Ok(())
    }

    #[test]
    fn a_question_preserves_the_original_child_and_has_no_embedded_tool_instruction() -> TestResult
    {
        let root = SessionId::new();
        let (mut app, spawner) = app_with_spawner(&root)?;
        let child = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&child, &root, "root-orchestrator", None);
        let _pending = comms
            .ask_parent(&child, &root, "root-orchestrator", "Tabelle A oder B?")
            .map_err(TestError::Unexpected)?;
        assert!(collect_parent_messages(&mut app));
        let notices = comms.pending_results(&root);
        let turn = notices[0].body();
        assert!(turn.contains("[Frage von root-orchestrator"), "{turn}");
        assert!(!turn.contains("agent.message"), "{turn}");
        assert!(turn.contains(child.as_str()), "{turn}");
        Ok(())
    }

    #[test]
    fn expired_observation_retires_only_its_own_auto_turn_trigger() -> TestResult {
        use harw_types::background_result::{BackgroundResult, BackgroundSource};

        let root = SessionId::new();
        let (mut app, spawner) = app_with_spawner(&root)?;
        let child = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&child, &root, "root-orchestrator", None);
        let (question_id, _reply) = comms
            .ask_parent(&child, &root, "root-orchestrator", "Tabelle A oder B?")
            .map_err(TestError::Unexpected)?;
        let original = comms.pending_results(&root).pop().unwrap();
        assert!(collect_parent_messages(&mut app));
        let completion = BackgroundResult::capture(
            root.clone(),
            BackgroundSource::ChildCompletion {
                child: SessionId::new(),
                handoff: None,
            },
            "another child finished".into(),
        )
        .unwrap();
        assert!(super::observe_background_notice(&mut app, completion, true));

        comms.drop_question(&child, question_id);
        assert!(!collect_parent_messages(&mut app), "no duplicate display");
        assert!(
            take_auto_turn(&mut app),
            "the separate completion remains armed"
        );
        assert!(
            !take_auto_turn(&mut app),
            "the expired question no longer triggers"
        );
        assert_eq!(comms.pending_results(&root), vec![original]);
        Ok(())
    }

    /// Runde 7, Teil B6: eine Meldung, die erst nach dem Ende des Laufs
    /// abgeholt wird, ist als veraltet gekennzeichnet, weckt die UIA nicht
    /// und verlangt keine Antwort.
    #[test]
    fn a_message_of_a_finished_run_is_marked_stale() -> TestResult {
        let root = SessionId::new();
        let (mut app, spawner) = app_with_spawner(&root)?;
        let child = SessionId::new();
        let comms = spawner.child_comms();
        comms.open_journal(&child, &root, "root-orchestrator", Some("Umsetzen"));
        let _pending = comms
            .ask_parent(&child, &root, "root-orchestrator", "Tabelle A oder B?")
            .map_err(TestError::Unexpected)?;
        comms.close_journal(&child);
        assert!(collect_parent_messages(&mut app));
        assert!(
            !take_auto_turn(&mut app),
            "veraltete Meldung löst keinen Auto-Turn aus"
        );
        let lines = app
            .conversation
            .cells
            .last()
            .unwrap()
            .display_lines(100, app.theme);
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
                .contains(super::STALE_MARK)
        }));
        let record = comms.pending_results(&root).pop().unwrap();
        assert!(matches!(
            record.source(),
            harw_types::background_result::BackgroundSource::ChildMessage { question: true, .. }
        ));
        assert!(record.body().contains("Tabelle A oder B?"));
        assert!(!record.body().contains(super::STALE_MARK));
        assert!(!comms.has_pending_question(&child));
        Ok(())
    }
}
