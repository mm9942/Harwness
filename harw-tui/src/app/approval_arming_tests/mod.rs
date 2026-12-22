// ── Tests zur Scharfschaltung der Freigabefrage (W1-08) ──────────────────────

use super::tests::test_chat_app;
use super::*;
use crate::test_support::{TestResult, ctx};
use crossterm::event::KeyEventKind;
use ratatui::buffer::Buffer;

/// Tastendruck ohne Modifier.
fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Sichtbare Frage, Totzeit abgelaufen.
const ARMED: Duration = Duration::from_millis(900);

/// Pflichtfall G-008: ein `y` innerhalb der Totzeit gibt **nichts** frei.
#[test]
fn an_early_y_is_ignored_and_a_late_one_approves() -> TestResult {
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('y')), Duration::ZERO, true),
        ApprovalKeyAction::NotArmed
    );
    assert_eq!(
        classify_armed_approval_key(
            key(KeyCode::Char('y')),
            APPROVAL_ARMING_DELAY - Duration::from_millis(1),
            true
        ),
        ApprovalKeyAction::NotArmed
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('y')), APPROVAL_ARMING_DELAY, true),
        ApprovalKeyAction::Approve
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('Y')), ARMED, true),
        ApprovalKeyAction::Approve
    );
    Ok(())
}

/// Auch die Ablehnung per `n` ist der Tipp-Falle entzogen — sonst
/// beantwortete ein getipptes „nein" die Frage, bevor sie gelesen ist.
#[test]
fn an_early_n_is_ignored_and_a_late_one_rejects() -> TestResult {
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('n')), Duration::from_millis(10), true),
        ApprovalKeyAction::NotArmed
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('n')), ARMED, true),
        ApprovalKeyAction::Reject(REASON_OPERATOR_REJECTED)
    );
    Ok(())
}

/// Eine nicht sichtbare Frage (hochgescrollt) wird nie beantwortet.
#[test]
fn an_invisible_question_accepts_no_answer() -> TestResult {
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('y')), ARMED, false),
        ApprovalKeyAction::NotArmed
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('n')), ARMED, false),
        ApprovalKeyAction::NotArmed
    );
    Ok(())
}

/// Eine gedrückt gehaltene Taste ist keine Entscheidung.
#[test]
fn a_repeated_key_never_answers() -> TestResult {
    let repeat =
        KeyEvent::new_with_kind(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(
        classify_armed_approval_key(repeat, ARMED, true),
        ApprovalKeyAction::NotArmed
    );
    Ok(())
}

/// Abbruchtasten bleiben immer wirksam: sie lehnen ab (fail-safe).
#[test]
fn cancel_keys_stay_armed_because_they_reject() -> TestResult {
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Esc), Duration::ZERO, false),
        ApprovalKeyAction::Reject(REASON_OPERATOR_CANCELLED)
    );
    assert_eq!(
        classify_armed_approval_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Duration::ZERO,
            false
        ),
        ApprovalKeyAction::Reject(REASON_OPERATOR_CANCELLED)
    );
    Ok(())
}

/// `v` klappt jederzeit auf, andere Tasten bleiben bedeutungslos.
#[test]
fn v_toggles_details_and_other_keys_are_ignored() -> TestResult {
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('v')), Duration::ZERO, true),
        ApprovalKeyAction::ToggleDetails
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('V')), ARMED, false),
        ApprovalKeyAction::ToggleDetails
    );
    assert_eq!(
        classify_armed_approval_key(key(KeyCode::Char('x')), ARMED, true),
        ApprovalKeyAction::Ignore
    );
    assert_eq!(
        classify_armed_approval_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            ARMED,
            true
        ),
        ApprovalKeyAction::Ignore
    );
    Ok(())
}

/// Der Anzeigezustand schaltet nach dem erneuten Anzeigen einer Frage
/// (Rearm) wieder scharf.
///
/// Seit der Umstellung auf das Freigabe-Panel gibt es keinen eigenen
/// `ApprovalPresentation`-Wrapper mit `since_shown`/`rearm` mehr — die
/// Schleife in `drive_pauses_to_completion` hält nur noch ein rohes
/// `Option<Instant>` (`dialog_shown_at`) und setzt es bei jeder neuen
/// Frage auf `Instant::now()` zurück. Die geprüfte Eigenschaft bleibt
/// dieselbe — nur direkt an der Bedingungsfunktion des Panels
/// ([`approval_dialog_key_is_armed`]) statt am inzwischen entfernten
/// Wrapper: vor dem Rearm (Anzeigedauer erreicht die Verzögerung) ist die
/// Taste scharf, unmittelbar danach (Anzeigedauer zurück auf null) wieder
/// nicht.
#[test]
fn rearm_restarts_the_arming_delay() -> TestResult {
    let answer_key = key(KeyCode::Char('y'));

    assert!(approval_dialog_key_is_armed(answer_key, ARMED));
    // Rearm: eine neu eingetroffene Frage setzt die seit dem Anzeigen
    // verstrichene Zeit auf null zurück.
    assert!(!approval_dialog_key_is_armed(answer_key, Duration::ZERO));
    Ok(())
}

// ── Host-Permit-Dialog (Plan „UIA-Shell-Worker und Shell-Modus", Schritt 2) ──
//
// Der Frage-/Antwortvertrag (`HostPermitPrompt`) und die
// Ausstellungslogik (Ledger/Registry) leben inzwischen in
// `harw_tool_shell` (Vertrag) bzw. `harw_tool_shell::exec::ShellExecutor`
// (Ausstellung, eigenständig dort getestet). Die folgenden Tests prüfen
// deshalb nur noch, was `app.rs` selbst besitzt: welche Vorauswahl der
// Dialog anzeigt und welche Entscheidung der App-seitige Dispatch über
// den Antwortkanal der Frage zurücksendet.

/// Baut eine echte [`HostPermitPrompt`] über ihren öffentlichen
/// Konstruktor (`harw_tool_shell::host_permit_prompt::HostPermitPrompt::new`)
/// — denselben Vertrag, den
/// `harw_tool_shell::exec::ShellExecutor::authorize_host_command`
/// tatsächlich verwendet — statt die privaten Felder des Typs zu erraten.
fn build_host_permit_prompt(
    preselected: HostPermitVariant,
) -> (
    HostPermitPrompt,
    tokio::sync::oneshot::Receiver<Option<HostPermitVariant>>,
) {
    build_host_permit_prompt_for("host-process-worker@1", "echo hi", preselected)
}

/// Wie [`build_host_permit_prompt`], aber mit einstellbarer
/// `worker_definition`/`command` — für B6-Tests, die zwischen einer
/// Sandbox-Lease-Anfrage
/// ([`harw_tool_shell::SANDBOX_LEASE_WORKER_DEFINITION`]) und einer
/// gewöhnlichen Host-Befehlsanfrage unterscheiden müssen.
fn build_host_permit_prompt_for(
    worker_definition: &str,
    command: &str,
    preselected: HostPermitVariant,
) -> (
    HostPermitPrompt,
    tokio::sync::oneshot::Receiver<Option<HostPermitVariant>>,
) {
    HostPermitPrompt::new(
        "s1".to_owned(),
        worker_definition.to_owned(),
        command.to_owned(),
        std::path::PathBuf::from("/workspace"),
        preselected,
    )
}

/// `build_host_permit_dialog` wählt Option 0 (Einmalig) vor, wenn der
/// Aufrufer [`HostPermitVariant::SingleExecution`] vorgeschlagen hat
/// (Arbeitsmodus außerhalb von `shell`).
#[tokio::test]
async fn build_host_permit_dialog_preselects_single_execution() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let mut dialog = build_host_permit_dialog(&prompt);
    let action = dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(action, ChoiceAction::Chosen(0));
    assert!(prompt.deny());
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        None
    );
    Ok(())
}

/// `build_host_permit_dialog` wählt Option 1 (Host-Arbeitsphase) vor,
/// wenn der Aufrufer [`HostPermitVariant::SessionLease`] vorgeschlagen hat
/// (Shell-Modus).
#[tokio::test]
async fn build_host_permit_dialog_preselects_session_lease() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SessionLease);
    let mut dialog = build_host_permit_dialog(&prompt);
    let action = dialog.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(action, ChoiceAction::Chosen(1));
    assert!(prompt.deny());
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        None
    );
    Ok(())
}

/// Fix E (Teil 1b): dieselbe Erwartung wie beim Freigabe-Dialog
/// ([`ctrl_c_with_open_approval_dialog_cancels_turn_and_still_rejects_dialog`]),
/// hier für die Host-Permit-Frage — Ctrl+C bricht den Turn zusätzlich zum
/// bestehenden Verweigern der Frage kooperativ ab, statt nur die Frage
/// abzulehnen.
#[tokio::test]
async fn ctrl_c_with_open_host_permit_dialog_cancels_turn_and_still_denies_prompt() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let dialog = build_host_permit_dialog(&prompt);
    let mut app = test_chat_app()?;
    let cancel = CancelToken::new();
    app.turn_ui.active_cancel = Some(cancel.clone());
    app.turn_ui
        .deferred_input
        .push_back(TuiEvent::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
    app.approval.pending_host_permit_dialog = Some(dialog);
    app.approval.pending_host_permit = Some(prompt);
    let mut pending: Option<PendingApprovalPrompt> = None;
    let mut dialog_shown_at: Option<Instant> = None;
    let mut host_permit_shown_at = Some(Instant::now());

    cancel_turn_and_reject_open_dialogs(
        &mut app,
        &mut pending,
        &mut dialog_shown_at,
        &mut host_permit_shown_at,
    )
    .await;

    assert!(
        cancel.is_cancelled(),
        "Ctrl+C muss den Turn auch bei offenem Host-Permit-Dialog kooperativ abbrechen"
    );
    assert!(
        matches!(
            app.session_ui.pending_quit,
            Some(QuitArm {
                label: "Ctrl+C",
                ..
            })
        ),
        "Ctrl+C muss den zweistufigen Beenden-Hinweis scharfstellen"
    );
    assert_eq!(
        app.turn_ui.deferred_input.len(),
        1,
        "eingereihte Eingaben bleiben für die Auslieferung nach dem Abbruch"
    );
    assert!(app.turn_ui.queue_kept_at.is_some());
    assert!(app.approval.pending_host_permit.is_none());
    assert!(app.approval.pending_host_permit_dialog.is_none());
    assert!(host_permit_shown_at.is_none());

    // Bestehendes Verweigern bleibt zusätzlich bestehen, wird nicht ersetzt.
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        None,
        "Ctrl+C muss die Host-Permit-Frage weiterhin verweigern"
    );
    Ok(())
}

/// Rendert einen [`ChoiceDialog`] in einen ausreichend breiten Puffer und
/// gibt seinen sichtbaren Text als flachen String zurück — dasselbe
/// Muster wie `choice_dialog.rs`s eigene `test_render_contains_option_labels`.
fn rendered_choice_dialog(dialog: &ChoiceDialog) -> String {
    let area = Rect::new(0, 0, 90, 10);
    let mut buf = Buffer::empty(area);
    dialog.render(area, &mut buf, style::Theme::Dark);
    buf.content()
        .iter()
        .map(|cell| cell.symbol())
        .collect::<Vec<_>>()
        .join("")
}

/// B6: eine Sandbox-Lease-Anfrage
/// ([`harw_tool_shell::SANDBOX_LEASE_WORKER_DEFINITION`]) zeigt einen
/// eigenen Titel und rahmt `prompt.command()` als „Grund" statt als
/// auszuführenden Befehl.
#[test]
fn build_host_permit_dialog_uses_sandbox_lease_wording_for_the_lease_worker() -> TestResult {
    let (prompt, _answer) = build_host_permit_prompt_for(
        harw_tool_shell::SANDBOX_LEASE_WORKER_DEFINITION,
        "brauche Host-PATH für cargo",
        HostPermitVariant::SessionLease,
    );
    let dialog = build_host_permit_dialog(&prompt);
    let rendered = rendered_choice_dialog(&dialog);

    assert!(
        rendered.contains("Sandbox lease requested"),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("Reason: brauche Host-PATH für cargo"),
        "rendered: {rendered}"
    );
    assert!(
        !rendered.contains("Allow host execution?"),
        "rendered: {rendered}"
    );
    Ok(())
}

/// Ein gewöhnlicher Host-Befehl (nicht die Sandbox-Lease-Worker-
/// Definition) behält die bisherige Formulierung bei.
#[test]
fn build_host_permit_dialog_keeps_the_command_wording_for_other_workers() -> TestResult {
    let (prompt, _answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let dialog = build_host_permit_dialog(&prompt);
    let rendered = rendered_choice_dialog(&dialog);

    assert!(
        rendered.contains("Allow host execution?"),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("host-process-worker@1"),
        "rendered: {rendered}"
    );
    assert!(
        !rendered.contains("Sandbox lease requested"),
        "rendered: {rendered}"
    );
    Ok(())
}

/// B6: `open_host_permit_prompt` — die Funktion, die
/// `drive_turn_animated`s neuer `host_permit_prompts.recv()`-Arm bei
/// einer während des laufenden Turns eintreffenden Frage aufruft —
/// öffnet sofort Dialog und Frage. Ein vollständiger Test des
/// `select!`-Loops selbst existiert nicht (kein Test-Terminal/-Gateway
/// für `drive_turn_animated` vorhanden); dieser Test deckt die
/// tatsächliche Zustandsänderung ab, die den Dialog sichtbar macht.
#[test]
fn host_permit_prompt_arrival_opens_the_dialog_during_a_running_turn() -> TestResult {
    let mut app = test_chat_app()?;
    assert!(app.approval.pending_host_permit.is_none());
    assert!(app.approval.pending_host_permit_dialog.is_none());

    let (prompt, _answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let shown_at = open_host_permit_prompt(&mut app, prompt);

    assert!(app.approval.pending_host_permit.is_some());
    assert!(app.approval.pending_host_permit_dialog.is_some());
    assert!(shown_at.elapsed() < Duration::from_secs(1));
    Ok(())
}

/// `open_host_permit_prompt` lehnt eine noch offene ältere Frage ab,
/// statt sie still zu überschreiben (dieselbe K3-Regel wie beim
/// normalen Freigabe-Panel).
#[tokio::test]
async fn open_host_permit_prompt_denies_a_stale_open_prompt() -> TestResult {
    let mut app = test_chat_app()?;
    let (stale_prompt, stale_answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    open_host_permit_prompt(&mut app, stale_prompt);
    assert!(app.approval.pending_host_permit.is_some());

    let (fresh_prompt, _fresh_answer) = build_host_permit_prompt(HostPermitVariant::SessionLease);
    open_host_permit_prompt(&mut app, fresh_prompt);

    assert_eq!(
        stale_answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        None,
        "the stale prompt must be denied, not silently dropped"
    );
    assert!(app.approval.pending_host_permit.is_some());
    Ok(())
}

/// `apply_host_permit_decision` mit Options-Index 0 genehmigt genau die
/// Einzelfreigabe — der eigentliche Ledger-/Registry-Pfad ist bereits in
/// `harw_tool_shell::exec`'s eigenen Tests abgedeckt; hier wird nur
/// geprüft, dass der App-seitige Dispatch die richtige Variante über den
/// Antwortkanal sendet und die erwartete Systemzeile anhängt.
#[tokio::test]
async fn apply_host_permit_decision_index_zero_approves_single_execution() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let mut app = test_chat_app()?;
    apply_host_permit_decision(&mut app, prompt, 0);
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        Some(HostPermitVariant::SingleExecution)
    );
    assert!(
        app.conversation.cells.iter().any(|cell| cell
            .display_lines(80, app.theme)
            .iter()
            .any(|line| line_contains(line, "approved once"))),
        "a system line must confirm the single-execution approval"
    );
    Ok(())
}

/// `apply_host_permit_decision` mit Options-Index 1 genehmigt die
/// Host-Arbeitsphase.
#[tokio::test]
async fn apply_host_permit_decision_index_one_approves_session_lease() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SessionLease);
    let mut app = test_chat_app()?;
    apply_host_permit_decision(&mut app, prompt, 1);
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        Some(HostPermitVariant::SessionLease)
    );
    assert!(
        app.conversation.cells.iter().any(|cell| cell
            .display_lines(80, app.theme)
            .iter()
            .any(|line| line_contains(line, "HOST MODE ACTIVE"))),
        "a system line must confirm the session-lease approval"
    );
    Ok(())
}

/// Nutzerentscheidung 2026-09-24: unter „Full Access" wird eine
/// Host-Permit-Frage (`request_host`, Sandbox-Lease) ohne Dialog mit einer
/// Sitzungs-Lease beantwortet; unter `ask`/`auto` kommt sie zurück und der
/// Dialog öffnet wie bisher.
#[tokio::test]
async fn full_access_grants_a_host_session_lease_without_a_dialog() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let mut app = test_chat_app()?;
    let handed_back =
        auto_grant_host_permit_in_mode(&mut app, prompt, Some(ApprovalMode::FullAccess));
    assert!(handed_back.is_none(), "Full Access beantwortet selbst");
    assert!(app.approval.pending_host_permit.is_none());
    assert!(app.approval.pending_host_permit_dialog.is_none());
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        Some(HostPermitVariant::SessionLease)
    );
    assert!(
        app.conversation.cells.iter().any(|cell| cell
            .display_lines(80, app.theme)
            .iter()
            .any(|line| line_contains(line, "HOST MODE ACTIVE"))),
        "a system line must confirm the automatic session lease"
    );

    for mode in [
        None,
        Some(ApprovalMode::AlwaysAsk),
        Some(ApprovalMode::Delegated),
    ] {
        let (prompt, _answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
        assert!(
            auto_grant_host_permit_in_mode(&mut app, prompt, mode).is_some(),
            "{mode:?} muss den Dialog zeigen"
        );
    }
    Ok(())
}

/// Jeder andere Options-Index (hier: die „Nein"-Option, Index 2) lehnt ab
/// — fail-closed statt eines Panics bei einem unerwarteten Index.
#[tokio::test]
async fn apply_host_permit_decision_any_other_index_denies() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    let mut app = test_chat_app()?;
    apply_host_permit_decision(&mut app, prompt, 2);
    assert_eq!(
        answer
            .await
            .map_err(ctx("responder must deliver an answer"))?,
        None
    );
    Ok(())
}

/// Fällt der Fragekanal weg, ohne dass je geantwortet wurde (z. B. der
/// Dialog wird verworfen, ohne `approve`/`deny` aufzurufen), schließt
/// [`HostPermitPrompt`]s `Drop` den Antwortkanal — der Empfänger sieht
/// `Err`, nie eine stillschweigende Zustimmung. Dieselbe Sicherheitsregel
/// wie beim normalen Freigabe-Panel: Ablehnung ist der Default.
#[tokio::test]
async fn dropped_host_permit_prompt_fails_closed() -> TestResult {
    let (prompt, answer) = build_host_permit_prompt(HostPermitVariant::SingleExecution);
    drop(prompt);
    assert!(
        answer.await.is_err(),
        "a dropped prompt must close the answer channel instead of implicitly approving"
    );
    Ok(())
}

/// Kleiner Helfer, der eine gerenderte [`Line`] auf enthaltenen Text prüft
/// (Spans zu einem String zusammengefügt), ohne von der genauen
/// Span-Aufteilung abzuhängen.
fn line_contains(line: &Line<'static>, needle: &str) -> bool {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
        .contains(needle)
}
