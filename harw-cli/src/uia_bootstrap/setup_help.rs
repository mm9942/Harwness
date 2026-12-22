//! Befristete Einrichtungshilfe vor der ersten UIA-Auswahl.
//!
//! Ist ein Modellweg konfiguriert, aber noch keine UIA gewählt, bietet
//! [`offer`] ein kurzes Gespräch mit dem Vorgabemodell an (Vorgabe: Nein). Das
//! Modell kann nur den Einrichtungsstand lesen und einen Vorschlag vormerken.
//! Vorschläge liegen ausschließlich im Speicher; geschrieben wird allein im
//! deterministischen Dialog von [`super`] nach dessen Bestätigung.
//!
//! Ohne Modellweg, ohne Terminal, bei „Nein“ und bei jedem Modellfehler läuft
//! die Einrichtung ohne Modell weiter. Wird zwischenzeitlich anderswo eine UIA
//! gewählt, endet die Hilfe sofort und die Vorschläge verfallen.
//!
//! Modelltext und Werkzeugargumente sind nicht vertrauenswürdig: Vorschläge
//! werden geprüft, Ausgaben laufen durch [`terminal_text`], und weder
//! Fehlertexte des Providers noch Gesprächsinhalte werden ausgegeben oder
//! protokolliert.

use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use harw_config::ResolvedConfig;
use harw_core::context_budget::{TokenCalibration, estimate_request_tokens};
use harw_core::model::StopReason;
use harw_core::{ConversationHistory, ModelProvider, ModelRequest, ModelResponse, ToolCallResult};
use harw_extension_api::types::LoadedInstructions;
use harw_install::doctor::{CheckOutcome, DoctorCheck as _, HomePermsCheck};
use harw_registry_defaults::setup_help::{
    SetupHelpCall, SetupHelpRole, SetupHelpSituation, UiaProposal,
};
use harw_tools::ToolCall;
use harw_types::ProviderId;
use serde_json::{Value, json};

/// Höchstzahl der Nachrichten der Nutzerin je Gespräch.
const MAX_USER_MESSAGES: u32 = 12;
/// Höchstlänge einer Nachricht in Zeichen.
const MAX_MESSAGE_CHARS: usize = 2000;
/// Höchstzahl der Modellanfragen je Nachricht.
const MAX_ROUNDS_PER_MESSAGE: u32 = 4;
/// Höchstlänge von Selbstverständnis und Persönlichkeit in Zeichen.
const MAX_PROPOSAL_CHARS: usize = 1000;
/// Obergrenze der Ausgabe-Tokens je Anfrage.
const MAX_OUTPUT_TOKENS: u64 = 1024;
/// Obergrenze eines Werkzeugergebnisses in Bytes.
const MAX_RESULT_BYTES: usize = 4096;
/// Zeitgrenze einer einzelnen Modellanfrage.
const MAX_REQUEST_TIME: Duration = Duration::from_secs(60);

const UNAVAILABLE_LINE: &str =
    "Einrichtungshilfe nicht verfügbar; die Einrichtung geht ohne Modell weiter.";
const MODEL_FAILED_LINE: &str =
    "Das Modell hat nicht geantwortet; die Einrichtung geht ohne Modell weiter.";
const SELECTION_UNREADABLE_LINE: &str =
    "Der UIA-Stand ist nicht lesbar; die Einrichtungshilfe endet ohne Vorschlag.";
const LIMIT_LINE: &str =
    "Die Grenze der Einrichtungshilfe ist erreicht; die Einrichtung geht ohne Modell weiter.";
const TOO_LONG_LINE: &str =
    "Die Nachricht ist zu lang (höchstens 2000 Zeichen) und wurde nicht gesendet.";
const INCOMPLETE_LINE: &str = "(Die Antwort des Modells ist leer oder unvollständig.)";

/// Im Gespräch vorgemerkte, geprüfte Vorschläge.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Proposals {
    /// Vorbelegung des Einrichtungsdialogs.
    pub(super) uia: Option<UiaProposal>,
    /// Markierung in der Auswahlliste.
    pub(super) selection: Option<String>,
}

/// Ausgang der Einrichtungshilfe.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HelpOutcome {
    /// Weiter im deterministischen Dialog, ggf. mit Vorschlägen.
    Continue(Proposals),
    /// Während der Hilfe wurde anderswo diese UIA gewählt.
    UiaChosen(String),
}

/// Bietet die Einrichtungshilfe an und führt sie nach einem ausdrücklichen Ja.
///
/// Zugangsdaten werden erst nach dem Ja geöffnet, und erst danach geht eine
/// Anfrage an den Provider. Kehrt mit `Continue` ohne Vorschläge zurück, wenn
/// Modellweg oder Terminal fehlen, die Hilfe abgelehnt wird oder nicht startet.
///
/// # Errors
/// Nur Ein-/Ausgabefehler des Terminals einschließlich EOF.
pub(super) fn offer(
    home: &Path,
    config: &ResolvedConfig,
    candidates: &[String],
) -> Result<HelpOutcome, String> {
    let proceed = || HelpOutcome::Continue(Proposals::default());
    let Some((provider_name, model_name)) = configured_route(config) else {
        return Ok(proceed());
    };
    if super::require_terminal().is_err() {
        return Ok(proceed());
    }

    let several = candidates.len() > 1;
    eprintln!("Es ist noch keine UIA gewählt. Ein Modell kann bei der Einrichtung helfen.");
    eprintln!(
        "  Provider/Modell: {} / {}",
        terminal_text(provider_name),
        terminal_text(model_name)
    );
    if several {
        eprintln!(
            "  An diesen Provider gehen deine Nachrichten, der Einrichtungsstand und die IDs der installierten UIAs."
        );
    } else {
        eprintln!("  An diesen Provider gehen deine Nachrichten und der Einrichtungsstand.");
    }
    eprintln!("  Die Hilfe kann nichts speichern. Die Einrichtung geht auch ohne sie.");
    if !super::confirm("Einrichtungshilfe mit diesem Modell starten?")? {
        return Ok(proceed());
    }

    let situation = if several {
        SetupHelpSituation::SeveralDefinitions
    } else {
        SetupHelpSituation::NoDefinition
    };
    let Some((role, provider, runtime)) = prepare(home, config, situation) else {
        eprintln!("{UNAVAILABLE_LINE}");
        return Ok(proceed());
    };
    let status = || status_report(home, config, candidates);
    let chosen = || chosen_uia(home);
    let session = HelpSession {
        role: &role,
        provider_id: ProviderId::from(provider_name),
        candidates,
        status: &status,
        chosen: &chosen,
    };
    let mut ask = |request: ModelRequest, remaining: Duration| {
        // Der Timer braucht den Laufzeitkontext und entsteht deshalb im
        // async-Block. Fehlertexte des Providers bleiben hier.
        let answer = runtime.block_on(async {
            tokio::time::timeout(remaining.min(MAX_REQUEST_TIME), provider.respond(request)).await
        });
        match answer {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) | Err(_) => Err(()),
        }
    };
    run_help(&session, &mut ask, &mut TerminalConsole)
}

/// Der ausdrücklich konfigurierte Modellweg als `(Provider, Modell)`.
///
/// Kein Ausweichen auf einen anderen Provider: Vorgabe-Provider vorhanden und
/// aktiviert, Vorgabemodell nicht leer, sonst `None`.
fn configured_route(config: &ResolvedConfig) -> Option<(&str, &str)> {
    let provider = config.harness.default_provider.as_deref()?;
    let model = config.harness.default_model.as_deref()?;
    let enabled = config
        .providers
        .get(provider)
        .is_some_and(|row| row.enabled);
    (enabled && !model.trim().is_empty()).then_some((provider, model))
}

/// Baut Rolle, Provider und Laufzeit; `None` bei jedem Fehler.
fn prepare(
    home: &Path,
    config: &ResolvedConfig,
    situation: SetupHelpSituation,
) -> Option<(
    SetupHelpRole,
    Box<dyn ModelProvider>,
    tokio::runtime::Runtime,
)> {
    let role = SetupHelpRole::load(situation).ok()?;
    let resolver =
        crate::secret_store::open_configured_secret_resolver_for_active_provider(home, config)
            .ok()?;
    let provider = harw_provider_http::build_provider_with_home(
        config,
        home,
        resolver
            .as_ref()
            .map(|resolver| resolver as &dyn harw_provider_http::SecretResolver),
    )
    .ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    Some((role, provider, runtime))
}

/// Liest nur lesend, ob das aktive Profil inzwischen eine UIA nennt.
///
/// Bewusst nicht über `ConfigWriter::open`: das legt Verzeichnisse an und
/// nimmt die Schreibsperre.
fn chosen_uia(home: &Path) -> Result<Option<String>, String> {
    let unreadable = || SELECTION_UNREADABLE_LINE.to_owned();
    let contents = match std::fs::read_to_string(super::active_profile_config(home)?) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable()),
    };
    let table: toml::Table = toml::from_str(&contents).map_err(|_| unreadable())?;
    match table.get("active_uia_definition") {
        None => Ok(None),
        Some(toml::Value::String(id)) => Ok(Some(id.clone())),
        Some(_) => Err(unreadable()),
    }
}

/// Der Einrichtungsstand für das Modell im Vokabular von `harw setup status`.
///
/// Belege sind feste Texte: keine Pfade, Adressen, Providernamen,
/// Zugangsdaten oder Fehlertexte. Was niemand prüft, bleibt `unknown`.
fn status_report(home: &Path, config: &ResolvedConfig, candidates: &[String]) -> Value {
    let check = |id: &str, status: &str, evidence: &str| json!({"id": id, "status": status, "evidence": evidence});
    let permissions = if cfg!(unix) {
        match HomePermsCheck::new(home).run() {
            CheckOutcome::Ok(_) => check("home_permissions", "pass", "mode_0700"),
            CheckOutcome::Warn(_) | CheckOutcome::Fail(_) => {
                check("home_permissions", "warn", "mode_unverified_or_not_0700")
            }
        }
    } else {
        check("home_permissions", "unsupported", "unix_mode_unavailable")
    };
    let configuration = if config.validate().is_ok() {
        check("configuration", "pass", "resolved_configuration_validated")
    } else {
        check("configuration", "fail", "validation_failed")
    };
    let onboarding = if crate::onboarding::workspace_setup_seen(config) {
        check("onboarding", "pass", "workspace_setup_seen")
    } else {
        check("onboarding", "warn", "first_run_setup_available")
    };
    json!({
        "version": 1,
        "target": "local_home_and_active_profile",
        "observed_at_unix": time::OffsetDateTime::now_utc().unix_timestamp(),
        "checks": [
            permissions,
            configuration,
            onboarding,
            // Die Hilfe startet nur mit `configured_route`.
            check("provider_selection", "pass", "enabled_default_in_configuration"),
            check("model_selection", "pass", "explicit_default_in_configuration"),
            check("provider_authentication", "unknown", "no_live_probe"),
            check("gateway_health", "unknown", "no_live_probe"),
            check("active_uia", "warn", "none_selected"),
        ],
        "uia_candidates": candidates,
    })
}

/// Ein- und Ausgabe des Gesprächs; in Tests ohne Terminal.
trait HelpConsole {
    fn read(&mut self) -> Result<String, String>;
    fn show(&mut self, text: &str);
}

struct TerminalConsole;

impl HelpConsole for TerminalConsole {
    fn read(&mut self) -> Result<String, String> {
        super::prompt_line("Frage (leer = weiter zur Einrichtung)")
    }

    fn show(&mut self, text: &str) {
        eprintln!("{text}");
    }
}

/// Eine Modellanfrage mit der verbleibenden Modellzeit; `Err(())` für jeden
/// Fehler einschließlich Zeitüberschreitung.
type Ask<'a> = dyn FnMut(ModelRequest, Duration) -> Result<ModelResponse, ()> + 'a;

/// Die festen Eingaben eines Gesprächs.
struct HelpSession<'a> {
    role: &'a SetupHelpRole,
    provider_id: ProviderId,
    candidates: &'a [String],
    status: &'a dyn Fn() -> Value,
    chosen: &'a dyn Fn() -> Result<Option<String>, String>,
}

/// Warum ein Gespräch vor der leeren Zeile endet.
enum End {
    /// Hinweis zeigen, bisherige Vorschläge behalten.
    Keep(&'static str),
    /// Hinweis zeigen, Vorschläge verwerfen.
    Discard(&'static str),
    /// Anderswo wurde eine UIA gewählt.
    Chosen(String),
}

/// Führt das Gespräch ohne Kenntnis von Terminal und Netz.
fn run_help(
    session: &HelpSession<'_>,
    ask: &mut Ask<'_>,
    console: &mut dyn HelpConsole,
) -> Result<HelpOutcome, String> {
    let limits = session.role.limits();
    let mut run = HelpRun {
        session,
        history: ConversationHistory::new(),
        proposals: Proposals::default(),
        tokens: limits.max_tokens,
        calls: usize::try_from(limits.max_tool_calls).unwrap_or(usize::MAX),
        time: Duration::from_secs(limits.max_wall_secs),
    };
    let ended = match run.converse(ask, console)? {
        Ok(()) => run.selection(),
        Err(End::Keep(line)) => {
            console.show(line);
            run.selection()
        }
        Err(end) => Err(end),
    };
    Ok(match ended {
        Ok(()) => HelpOutcome::Continue(run.proposals),
        Err(End::Chosen(id)) => HelpOutcome::UiaChosen(id),
        Err(End::Keep(line) | End::Discard(line)) => {
            console.show(line);
            HelpOutcome::Continue(Proposals::default())
        }
    })
}

/// Laufender Zustand eines Gesprächs mit den Restbudgets.
struct HelpRun<'s, 'a> {
    session: &'s HelpSession<'a>,
    history: ConversationHistory,
    proposals: Proposals,
    tokens: u64,
    calls: usize,
    /// Verbleibende Modellzeit; die Tippzeit des Menschen zählt nicht.
    time: Duration,
}

impl HelpRun<'_, '_> {
    /// Liest Nachrichten bis zur leeren Zeile oder bis das Gespräch endet.
    /// Der äußere Fehler ist ein Terminalfehler.
    fn converse(
        &mut self,
        ask: &mut Ask<'_>,
        console: &mut dyn HelpConsole,
    ) -> Result<Result<(), End>, String> {
        let mut messages = 0;
        while messages < MAX_USER_MESSAGES {
            let input = console.read()?;
            let text = input.trim();
            if text.is_empty() {
                return Ok(Ok(()));
            }
            if text.chars().count() > MAX_MESSAGE_CHARS {
                console.show(TOO_LONG_LINE);
                continue;
            }
            messages += 1;
            self.history.push_user_text(text);
            if let Err(end) = self.answer(ask, console) {
                return Ok(Err(end));
            }
        }
        Ok(Err(End::Keep(LIMIT_LINE)))
    }

    /// Beantwortet eine Nachricht in höchstens [`MAX_ROUNDS_PER_MESSAGE`] Runden.
    fn answer(&mut self, ask: &mut Ask<'_>, console: &mut dyn HelpConsole) -> Result<(), End> {
        for _ in 0..MAX_ROUNDS_PER_MESSAGE {
            self.selection()?;
            let response = self.request(ask)?;
            // Eine abgebrochene Antwort kann halbe Werkzeugaufrufe tragen.
            let interrupted = matches!(
                response.stop,
                StopReason::StreamInterrupted
                    | StopReason::StreamTransportInterrupted
                    | StopReason::IncompleteUnknown
            );
            let text = response.message.filter(|text| !text.trim().is_empty());
            let calls = if interrupted {
                Vec::new()
            } else {
                response.tool_calls
            };
            let empty = text.is_none() && calls.is_empty();
            if let Some(text) = text {
                console.show(&terminal_text(&text));
                self.history.push_assistant_text(text, None);
            }
            if interrupted || empty {
                console.show(INCOMPLETE_LINE);
                return Ok(());
            }
            if calls.is_empty() {
                return Ok(());
            }
            self.selection()?;
            self.calls = self
                .calls
                .checked_sub(calls.len())
                .ok_or(End::Keep(LIMIT_LINE))?;
            for call in calls {
                let result = self.execute(&call);
                self.history
                    .push_tool_call(call.id.clone(), call.name.as_str(), call.arguments);
                self.history.push_tool_result(call.id, result, 0);
            }
        }
        Err(End::Keep(LIMIT_LINE))
    }

    /// Sendet genau eine Anfrage innerhalb der Restbudgets, ohne Wiederholung.
    fn request(&mut self, ask: &mut Ask<'_>) -> Result<ModelResponse, End> {
        let mut request = ModelRequest::new(
            LoadedInstructions {
                system_prompt: self.session.role.system_prompt().to_owned(),
                fragments: Vec::new(),
            },
            Vec::new(),
            self.history.clone(),
            self.session.role.tools().to_vec(),
        );
        request.provider_id = Some(self.session.provider_id.clone());
        request.tool_result_max_bytes = Some(MAX_RESULT_BYTES);
        let estimate = estimate_request_tokens(&request, &TokenCalibration::default());
        let output_cap = self
            .tokens
            .checked_sub(estimate)
            .map(|left| left.min(MAX_OUTPUT_TOKENS))
            .filter(|cap| *cap > 0)
            .and_then(|cap| u32::try_from(cap).ok())
            .ok_or(End::Keep(LIMIT_LINE))?;
        if self.time.is_zero() {
            return Err(End::Keep(LIMIT_LINE));
        }
        request.max_output_tokens = Some(output_cap);
        let started = Instant::now();
        let answer = ask(request, self.time);
        self.time = self.time.saturating_sub(started.elapsed());
        let response = answer.map_err(|()| End::Keep(MODEL_FAILED_LINE))?;
        self.tokens = self.tokens.saturating_sub(charged_tokens(
            response.usage.fresh_tokens(),
            estimate,
            output_cap,
        ));
        Ok(response)
    }

    /// Bricht ab, sobald eine UIA gewählt oder der Stand nicht lesbar ist.
    fn selection(&self) -> Result<(), End> {
        match (self.session.chosen)() {
            Ok(None) => Ok(()),
            Ok(Some(id)) => Err(End::Chosen(id)),
            Err(_) => Err(End::Discard(SELECTION_UNREADABLE_LINE)),
        }
    }

    /// Führt einen Aufruf aus: Stand lesen oder Vorschlag im Speicher ersetzen.
    fn execute(&mut self, call: &ToolCall) -> ToolCallResult {
        let recorded = match self.session.role.parse_call(call) {
            Ok(SetupHelpCall::Status) => return ToolCallResult::success((self.session.status)()),
            Ok(SetupHelpCall::ProposeUia(proposal)) => {
                checked_uia(proposal).map(|proposal| self.proposals.uia = Some(proposal))
            }
            Ok(SetupHelpCall::ProposeSelection(id)) => {
                if self.session.candidates.contains(&id) {
                    self.proposals.selection = Some(id);
                    Ok(())
                } else {
                    Err("Unbekannte Definitions-ID; es wurde nichts vorgemerkt.")
                }
            }
            Err(message) => Err(message),
        };
        match recorded {
            Ok(()) => ToolCallResult::success(json!({
                "recorded": true,
                "applied": false,
                "next": "human_confirms_in_setup_dialog",
            })),
            Err(message) => ToolCallResult::error(message),
        }
    }
}

/// Verbrauch einer Antwort; `0` heißt nicht gemeldet und zählt als Schätzung
/// plus volle Ausgabegrenze.
fn charged_tokens(reported: u64, estimate: u64, output_cap: u32) -> u64 {
    if reported == 0 {
        estimate.saturating_add(u64::from(output_cap))
    } else {
        reported
    }
}

/// Prüft einen Vorschlag für eine neue UIA.
fn checked_uia(proposal: UiaProposal) -> Result<UiaProposal, &'static str> {
    if !harw_protocol::uia::is_safe_display_name(&proposal.name) {
        return Err(
            "Der Name ist zu lang oder enthält unzulässige Zeichen; es wurde nichts vorgemerkt.",
        );
    }
    Ok(UiaProposal {
        name: proposal.name,
        identity: checked_line(proposal.identity)?,
        personality: checked_line(proposal.personality)?,
    })
}

/// Eine getrimmte, einzeilige Angabe; leer wird `None`.
fn checked_line(text: Option<String>) -> Result<Option<String>, &'static str> {
    let Some(text) = text else {
        return Ok(None);
    };
    let text = text.trim();
    if text.chars().count() > MAX_PROPOSAL_CHARS
        || text
            .chars()
            .any(|ch| ch.is_control() || is_layout_control(ch))
    {
        return Err(
            "Eine Angabe ist zu lang, mehrzeilig oder enthält unzulässige Zeichen; es wurde nichts vorgemerkt.",
        );
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

/// Unsichtbare Richtungs- und Umbruchzeichen, die eine Anzeige verfälschen.
fn is_layout_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}'
    )
}

/// Text ohne Steuerzeichen für das Terminal; nur `\n` bleibt.
fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch == '\n' || !(ch.is_control() || is_layout_control(*ch)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeMap, VecDeque};
    use std::path::PathBuf;

    use harw_core::ModelMessage;
    use harw_tools::{ToolName, ToolSpec};
    use harw_types::{TokenUsage, ToolCallId};

    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    const PROVIDER: &str = "private-provider-marker";

    struct Script {
        lines: VecDeque<String>,
        shown: Vec<String>,
    }

    impl HelpConsole for Script {
        fn read(&mut self) -> Result<String, String> {
            Ok(self.lines.pop_front().unwrap_or_default())
        }

        fn show(&mut self, text: &str) {
            self.shown.push(text.to_owned());
        }
    }

    /// Ergebnis eines geskripteten Gesprächs.
    struct Played {
        outcome: HelpOutcome,
        requests: Vec<ModelRequest>,
        shown: Vec<String>,
    }

    impl Played {
        /// Alle Werkzeugergebnisse im Verlauf der letzten Anfrage.
        fn results(&self) -> Vec<ToolCallResult> {
            self.requests
                .last()
                .map(|request| request.history.to_model_messages())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|message| match message {
                    ModelMessage::ToolResult { result, .. } => Some(result),
                    _ => None,
                })
                .collect()
        }
    }

    fn play_with(
        candidates: &[String],
        status: &dyn Fn() -> Value,
        chosen: &dyn Fn() -> Result<Option<String>, String>,
        lines: &[&str],
        responses: Vec<Result<ModelResponse, ()>>,
    ) -> TestResult<Played> {
        let situation = if candidates.is_empty() {
            SetupHelpSituation::NoDefinition
        } else {
            SetupHelpSituation::SeveralDefinitions
        };
        let role = SetupHelpRole::load(situation).map_err(ctx("load setup help"))?;
        let session = HelpSession {
            role: &role,
            provider_id: ProviderId::from(PROVIDER),
            candidates,
            status,
            chosen,
        };
        let mut console = Script {
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
            shown: Vec::new(),
        };
        let mut responses = VecDeque::from(responses);
        let mut requests = Vec::new();
        let mut ask = |request: ModelRequest, _remaining: Duration| {
            requests.push(request);
            responses.pop_front().unwrap_or(Err(()))
        };
        let outcome = run_help(&session, &mut ask, &mut console).map_err(ctx("run setup help"))?;
        Ok(Played {
            outcome,
            requests,
            shown: console.shown,
        })
    }

    fn play(
        candidates: &[String],
        lines: &[&str],
        responses: Vec<Result<ModelResponse, ()>>,
    ) -> TestResult<Played> {
        play_with(
            candidates,
            &|| json!({"marker": "status"}),
            &|| Ok(None),
            lines,
            responses,
        )
    }

    fn calls(calls: &[(&str, Value)]) -> Result<ModelResponse, ()> {
        Ok(ModelResponse {
            tool_calls: calls
                .iter()
                .map(|(name, arguments)| ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new(*name),
                    arguments: arguments.clone(),
                })
                .collect(),
            stop: StopReason::ToolUse,
            ..ModelResponse::default()
        })
    }

    fn two_candidates() -> Vec<String> {
        vec![
            "harwness.agent.ada@1".to_owned(),
            "harwness.agent.bob@1".to_owned(),
        ]
    }

    fn config(enabled: bool, model: &str) -> TestResult<ResolvedConfig> {
        let mut config = ResolvedConfig::default();
        config.providers.insert(
            PROVIDER.to_owned(),
            toml::from_str(&format!(
                "name = \"{PROVIDER}\"\napi = \"openai-compatible\"\nbase_url = \"https://example.test\"\nenabled = {enabled}\n"
            ))
            .map_err(ctx("valid test provider"))?,
        );
        config.harness.default_provider = Some(PROVIDER.to_owned());
        config.harness.default_model = Some(model.to_owned());
        Ok(config)
    }

    fn snapshot(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> TestResult {
        for entry in std::fs::read_dir(dir).map_err(ctx("read test directory"))? {
            let path = entry.map_err(ctx("read test entry"))?.path();
            if path.is_dir() {
                files.insert(path.clone(), Vec::new());
                snapshot(&path, files)?;
            } else {
                let contents = std::fs::read(&path).map_err(ctx("read test file"))?;
                files.insert(path, contents);
            }
        }
        Ok(())
    }

    #[test]
    fn configured_route_needs_an_enabled_default_and_a_model() -> TestResult {
        assert_eq!(configured_route(&ResolvedConfig::default()), None);
        assert_eq!(configured_route(&config(false, "model-a")?), None);
        assert_eq!(configured_route(&config(true, "  ")?), None);
        let mut dangling = config(true, "model-a")?;
        dangling.harness.default_provider = Some("missing".to_owned());
        assert_eq!(configured_route(&dangling), None);
        assert_eq!(
            configured_route(&config(true, "model-a")?),
            Some((PROVIDER, "model-a"))
        );
        Ok(())
    }

    #[test]
    fn no_route_continues_without_a_question() {
        assert_eq!(
            offer(Path::new("unused"), &ResolvedConfig::default(), &[]),
            Ok(HelpOutcome::Continue(Proposals::default()))
        );
    }

    #[test]
    fn empty_first_line_never_asks_the_model() -> TestResult {
        let played = play(&[], &["  "], vec![Ok(ModelResponse::text("nie"))])?;
        assert!(played.requests.is_empty());
        assert_eq!(played.outcome, HelpOutcome::Continue(Proposals::default()));
        Ok(())
    }

    #[test]
    fn overlong_message_is_not_sent() -> TestResult {
        let long = "x".repeat(MAX_MESSAGE_CHARS + 1);
        let played = play(&[], &[&long], Vec::new())?;
        assert!(played.requests.is_empty());
        assert_eq!(played.shown, [TOO_LONG_LINE]);
        Ok(())
    }

    #[test]
    fn status_result_reaches_the_second_request() -> TestResult {
        for (candidates, proposal) in [
            (Vec::new(), "setup.propose_uia"),
            (two_candidates(), "setup.propose_selection"),
        ] {
            let played = play(
                &candidates,
                &["Wie ist der Stand?"],
                vec![
                    calls(&[("setup.status", json!({}))]),
                    Ok(ModelResponse::text("Alles gelesen.")),
                ],
            )?;
            assert_eq!(played.requests.len(), 2);
            assert_eq!(
                played.results(),
                [ToolCallResult::success(json!({"marker": "status"}))]
            );
            for request in &played.requests {
                assert_eq!(request.provider_id, Some(ProviderId::from(PROVIDER)));
                assert!(request.model_id.is_none());
                let names: Vec<&str> = request.tools.iter().map(ToolSpec::name).collect();
                assert_eq!(names, ["setup.status", proposal]);
            }
            assert_eq!(played.shown, ["Alles gelesen."]);
        }
        Ok(())
    }

    #[test]
    fn proposal_is_recorded_without_touching_the_profile() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary home"))?;
        let home = temp.path();
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
            .map_err(ctx("active profile directory"))?;
        std::fs::create_dir_all(&profile).map_err(ctx("create test profile"))?;
        std::fs::write(profile.join("config.toml"), "# unverändert\n")
            .map_err(ctx("write test config"))?;
        let mut before = BTreeMap::new();
        snapshot(home, &mut before)?;

        let config = config(true, "model-a")?;
        let played = play_with(
            &[],
            &|| status_report(home, &config, &[]),
            &|| chosen_uia(home),
            &["Sie soll Ada heißen, ruhig im Ton."],
            vec![
                calls(&[
                    ("setup.status", Value::Null),
                    ("setup.propose_uia", json!({"name": "Alt"})),
                    (
                        "setup.propose_uia",
                        json!({"name": "Ada", "identity": "  ", "personality": " ruhig "}),
                    ),
                ]),
                Ok(ModelResponse::text("Vorgemerkt.")),
            ],
        )?;
        assert_eq!(
            played.outcome,
            HelpOutcome::Continue(Proposals {
                uia: Some(UiaProposal {
                    name: "Ada".to_owned(),
                    identity: None,
                    personality: Some("ruhig".to_owned()),
                }),
                selection: None,
            })
        );
        assert_eq!(
            played.results().last(),
            Some(&ToolCallResult::success(json!({
                "recorded": true,
                "applied": false,
                "next": "human_confirms_in_setup_dialog",
            })))
        );
        let mut after = BTreeMap::new();
        snapshot(home, &mut after)?;
        assert_eq!(before, after);
        Ok(())
    }

    #[test]
    fn selection_must_name_an_installed_candidate() -> TestResult {
        let played = play(
            &two_candidates(),
            &["Bob bitte"],
            vec![
                calls(&[(
                    "setup.propose_selection",
                    json!({"definition_id": "harwness.agent.bob@1"}),
                )]),
                Ok(ModelResponse::text("Vorgemerkt.")),
            ],
        )?;
        assert_eq!(
            played.outcome,
            HelpOutcome::Continue(Proposals {
                uia: None,
                selection: Some("harwness.agent.bob@1".to_owned()),
            })
        );
        Ok(())
    }

    #[test]
    fn invalid_calls_return_errors_and_record_nothing() -> TestResult {
        let long = "x".repeat(MAX_PROPOSAL_CHARS + 1);
        for (candidates, name, arguments) in [
            (Vec::new(), "fs.write", json!({"path": "marker"})),
            (
                two_candidates(),
                "setup.propose_selection",
                json!({"definition_id": "harwness.agent.marker@1"}),
            ),
            (
                Vec::new(),
                "setup.propose_uia",
                json!({"name": "marker\u{1b}[31m"}),
            ),
            (
                Vec::new(),
                "setup.propose_uia",
                json!({"name": "marker", "identity": long}),
            ),
            (
                Vec::new(),
                "setup.propose_uia",
                json!({"name": "marker", "personality": "eins\nzwei"}),
            ),
        ] {
            let played = play(
                &candidates,
                &["Bitte"],
                vec![
                    calls(&[(name, arguments)]),
                    Ok(ModelResponse::text("Nicht möglich.")),
                ],
            )?;
            assert_eq!(played.outcome, HelpOutcome::Continue(Proposals::default()));
            let results = played.results();
            assert_eq!(results.len(), 1, "{name}");
            assert!(
                results.iter().all(|result| matches!(
                    result,
                    ToolCallResult::Error { message } if !message.contains("marker")
                )),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn choosing_a_uia_elsewhere_ends_the_help() -> TestResult {
        let checks = Cell::new(0_u32);
        let chosen = || {
            checks.set(checks.get() + 1);
            // Vor der ersten Anfrage und vor den Werkzeugen noch offen.
            Ok((checks.get() > 2).then(|| "harwness.agent.ada@1".to_owned()))
        };
        let played = play_with(
            &[],
            &|| Value::Null,
            &chosen,
            &["Hilf mir", "noch eine Frage"],
            vec![
                calls(&[("setup.propose_uia", json!({"name": "Ada"}))]),
                Ok(ModelResponse::text("nie")),
            ],
        )?;
        assert_eq!(played.requests.len(), 1);
        assert_eq!(
            played.outcome,
            HelpOutcome::UiaChosen("harwness.agent.ada@1".to_owned())
        );
        Ok(())
    }

    #[test]
    fn unreadable_selection_discards_proposals() -> TestResult {
        let checks = Cell::new(0_u32);
        let chosen = || {
            checks.set(checks.get() + 1);
            if checks.get() > 2 {
                Err("marker".to_owned())
            } else {
                Ok(None)
            }
        };
        let played = play_with(
            &[],
            &|| Value::Null,
            &chosen,
            &["Hilf mir"],
            vec![calls(&[("setup.propose_uia", json!({"name": "Ada"}))])],
        )?;
        assert_eq!(played.outcome, HelpOutcome::Continue(Proposals::default()));
        assert_eq!(played.shown, [SELECTION_UNREADABLE_LINE]);
        Ok(())
    }

    #[test]
    fn chosen_uia_reads_only_the_active_profile() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary home"))?;
        let home = temp.path();
        assert_eq!(chosen_uia(home), Ok(None));
        let path = super::super::active_profile_config(home).map_err(ctx("profile config"))?;
        assert!(!path.exists());
        let parent = some_or(path.parent(), "profile directory")?;
        std::fs::create_dir_all(parent).map_err(ctx("create test profile"))?;
        for (contents, expected) in [
            ("", Some(None)),
            (
                "active_uia_definition = \"harwness.agent.ada@1\"\n",
                Some(Some("harwness.agent.ada@1".to_owned())),
            ),
            ("active_uia_definition = 1\n", None),
            ("active_uia_definition = \"marker\n", None),
        ] {
            std::fs::write(&path, contents).map_err(ctx("write test config"))?;
            assert_eq!(chosen_uia(home).ok(), expected);
        }
        Ok(())
    }

    #[test]
    fn model_error_keeps_recorded_proposals_and_is_not_retried() -> TestResult {
        let played = play(
            &[],
            &["Ada bitte", "nie gelesen"],
            vec![
                calls(&[("setup.propose_uia", json!({"name": "Ada"}))]),
                Err(()),
                Ok(ModelResponse::text("nie")),
            ],
        )?;
        assert_eq!(played.requests.len(), 2);
        assert_eq!(played.shown, [MODEL_FAILED_LINE]);
        assert!(matches!(
            played.outcome,
            HelpOutcome::Continue(Proposals { uia: Some(_), .. })
        ));
        Ok(())
    }

    #[test]
    fn interrupted_answer_drops_its_tool_calls() -> TestResult {
        let interrupted =
            calls(&[("setup.propose_uia", json!({"name": "Ada"}))]).map(|answer| ModelResponse {
                stop: StopReason::StreamInterrupted,
                ..answer
            });
        let played = play(&[], &["Ada bitte"], vec![interrupted])?;
        assert_eq!(played.requests.len(), 1);
        assert_eq!(played.shown, [INCOMPLETE_LINE]);
        assert_eq!(played.outcome, HelpOutcome::Continue(Proposals::default()));
        Ok(())
    }

    #[test]
    fn tool_call_and_round_limits_end_the_help() -> TestResult {
        let many: Vec<(&str, Value)> = (0..17).map(|_| ("setup.status", json!({}))).collect();
        let played = play(&[], &["Stand?", "nie gelesen"], vec![calls(&many)])?;
        assert_eq!(played.requests.len(), 1);
        assert_eq!(played.shown, [LIMIT_LINE]);

        let rounds = (0..6)
            .map(|_| calls(&[("setup.status", json!({}))]))
            .collect();
        let played = play(&[], &["Stand?", "nie gelesen"], rounds)?;
        assert_eq!(played.requests.len(), 4);
        assert_eq!(played.shown, [LIMIT_LINE]);
        Ok(())
    }

    #[test]
    fn unreported_usage_is_charged_and_the_token_budget_ends_the_help() -> TestResult {
        assert_eq!(charged_tokens(0, 100, 50), 150);
        assert_eq!(charged_tokens(7, 100, 50), 7);

        let spent = ModelResponse {
            usage: TokenUsage {
                input_tokens: 40_000,
                ..TokenUsage::default()
            },
            ..ModelResponse::text("Antwort")
        };
        let played = play(&[], &["eins", "zwei"], vec![Ok(spent)])?;
        assert_eq!(played.requests.len(), 1);
        assert_eq!(played.shown, ["Antwort", LIMIT_LINE]);
        Ok(())
    }

    #[test]
    fn status_hides_local_details_and_keeps_unknown_apart() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary home"))?;
        let report = status_report(temp.path(), &config(true, "model-a")?, &two_candidates());
        let rendered = report.to_string();
        assert!(!rendered.contains(PROVIDER));
        assert!(!rendered.contains("model-a"));
        assert!(!rendered.contains(&temp.path().display().to_string()));
        let checks = some_or(report["checks"].as_array(), "checks")?;
        for id in ["provider_authentication", "gateway_health"] {
            assert!(
                checks
                    .iter()
                    .any(|check| check["id"] == id && check["status"] == "unknown"),
                "{id}"
            );
        }
        assert_eq!(report["uia_candidates"], json!(two_candidates()));
        Ok(())
    }

    #[test]
    fn terminal_text_drops_escape_and_bidi_characters() {
        assert_eq!(
            terminal_text("a\u{1b}[31mb\r\n\u{202e}c\u{2066}\u{200f}\u{061c}d\u{9b}"),
            "a[31mb\ncd"
        );
    }
}
