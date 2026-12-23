//! Explicit, short-lived, operator-only endpoint diagnostics.

mod client;
pub(crate) use client::review::{
    AuthorizedEndpoint, CLEANUP, CaptureFit, CaptureOutcome, EndpointPin, Failure,
    InvestigationVisit, OwnerRead, ReviewVisit,
};
pub(crate) use client::session_coverage;
mod console;
pub(crate) mod server;

use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::PathBuf,
};

use harw_config::UiLanguage;
use harw_protocol::endpoint::{
    CapturePurpose, DiagnosticDestination, DiagnosticRights, DiagnosticSensitivity, GrantTerms,
};
use harw_tui::i18n::{tr_args_for, tr_for};

use crate::{cli::GlobalArgs, output::Printer};

const DISABLED: &str =
    "Die Diagnose ist für dieses Profil, Gerät oder diese Sitzung nicht freigegeben.";

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Eingerichteter Onion-Alias des Gateways. Bei lokaler Freigabe weglassen.
    #[arg(long, global = true)]
    host: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Args)]
struct Target {
    /// Genaue Kennung aus „harw diagnose list“.
    #[arg(long)]
    device: String,
}

/// Wofür die Erfassung gebraucht wird. Freigebende sehen genau diesen Zweck.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Purpose {
    /// Die Arbeit steht still.
    Stalled,
    /// Die Antwort ist langsam.
    Slow,
    /// Die Verbindung ist gestört.
    Connection,
    /// Anderer Grund.
    Other,
}

impl From<Purpose> for CapturePurpose {
    fn from(purpose: Purpose) -> Self {
        match purpose {
            Purpose::Stalled => Self::Stalled,
            Purpose::Slow => Self::Slow,
            Purpose::Connection => Self::Connection,
            Purpose::Other => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, clap::Args)]
struct CaptureOptions {
    /// Zweck der Erfassung. Ohne Angabe gilt „other“.
    #[arg(long, value_enum)]
    purpose: Option<Purpose>,
    /// Höchstzahl der Ereignisse, begrenzt durch die Freigabe.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=512))]
    max_events: Option<u16>,
    /// Höchstgröße in Byte, begrenzt durch die Freigabe.
    #[arg(long, value_parser = clap::value_parser!(u32).range(128..=65536))]
    max_bytes: Option<u32>,
}

impl CaptureOptions {
    fn stated(&self) -> bool {
        self.purpose.is_some() || self.max_events.is_some() || self.max_bytes.is_some()
    }
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Zeigt aktuell freigegebene Endpunkte und die Restdauer.
    List,
    /// Zeigt einen einmaligen Code zur Freigabe auf einem angemeldeten Android-Gerät.
    Invite,
    /// Zeigt den Status eines freigegebenen Endpunkts.
    Status(Target),
    /// Liest bereinigte Ereignisse. Mit --follow bis Strg+C oder zum Ablauf.
    Logs {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long)]
        follow: bool,
        #[arg(long, requires = "follow", value_parser = clap::value_parser!(u16).range(1..=600))]
        seconds: Option<u16>,
    },
    /// Bestätigt eine begrenzte Fortschrittserfassung und hält die Verbindung offen.
    Trace {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=600))]
        seconds: u16,
        #[command(flatten)]
        options: CaptureOptions,
    },
    /// Prüft den Zustand einer Erfassung, z. B. bei verlorener Bestätigung.
    CaptureStatus {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        capture: u64,
    },
    /// Beendet genau eine Erfassung. Abonnements bleiben bestehen.
    Stop {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        capture: u64,
    },
    /// Liest den Zustand einer eigenen freigegebenen Sitzung auf dem Server oder dem Handy.
    Session {
        #[command(flatten)]
        target: Target,
        /// Bei einem Handy nicht nötig: Es gilt der dort freigegebene Chat.
        #[arg(long)]
        session: Option<String>,
    },
    /// Öffnet die interaktive Ereignisansicht mit getrennten Abo- und Aufnahmefunktionen.
    Tui {
        #[command(flatten)]
        target: Target,
        /// Höchstdauer je Abo oder Erfassung.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=600))]
        seconds: u16,
        #[command(flatten)]
        options: CaptureOptions,
        /// Eigene freigegebene Serversitzung, deren Zustand mit „i“ gelesen werden kann.
        /// Bei einem Handy gilt der dort freigegebene Chat.
        #[arg(long)]
        session: Option<String>,
    },
    /// Vergleicht Handy und Server für dasselbe Gespräch und nennt die Stelle,
    /// an der es steht. Endet mit Strg+C oder nach der gewählten Dauer.
    Compare {
        /// Kennung des Handys aus „harw diagnose list“.
        #[arg(long)]
        phone: String,
        /// Kennung des Servers aus „harw diagnose list“.
        #[arg(long)]
        server: String,
        /// Höchstdauer der Erfassung auf beiden Geräten.
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(5..=600))]
        seconds: u16,
        /// Zweck der Erfassung. Ohne Angabe gilt „stalled“.
        #[arg(long, value_enum)]
        purpose: Option<Purpose>,
    },
    /// Zeigt eine Diagnosedatei vollständig an und speichert nach der
    /// Bestätigung genau diesen Inhalt. Sie enthält keine Gesprächsinhalte und
    /// keine Kennungen von Geräten oder Sitzungen. Die Freigabe muss den Export
    /// erlauben.
    Bundle {
        #[command(flatten)]
        target: Target,
        /// Neue Datei. Eine vorhandene wird nie überschrieben.
        #[arg(long)]
        output: PathBuf,
        /// Nur Ereignisse dieser Erfassung. Bis zu viermal möglich. Ohne Angabe
        /// alle derzeit lesbaren Ereignisse.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        capture: Vec<u64>,
        /// So lange hält die Quelle den geprüften Inhalt bereit.
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u16).range(10..=600))]
        seconds: u16,
    },
    /// Beendet eine dauerhafte Freigabe eines Handys für dieses Gerät.
    Withdraw {
        /// Nummer der dauerhaften Freigabe aus „harw diagnose list“.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        grant: u64,
    },
    /// Am Server eine eigene Sitzung für das registrierte Erstellergerät öffnen.
    /// Die Freigabe endet beim Schließen, mit Strg+C oder automatisch.
    /// Zeigt dabei Restdauer, laufende Erfassungen und Abos. Mit „s“ und Enter
    /// enden nur die Erfassungen.
    Allow {
        /// Registrierte Geräte-ID des Sitzungserstellers.
        #[arg(long)]
        device: String,
        #[arg(long)]
        session: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=600))]
        seconds: u16,
        /// Auch begrenzte Fortschrittserfassung nach erneuter Bestätigung zulassen.
        #[arg(long)]
        capture: bool,
        /// Nur die anonymisierten Kontextzähler dieser Sitzung freigeben.
        #[arg(long, conflicts_with = "capture")]
        context: bool,
        /// Keine Abos zulassen. Einzelne Abfragen bleiben möglich.
        #[arg(long, conflicts_with = "context")]
        no_subscribe: bool,
        /// Auch das Speichern einer geprüften Diagnosedatei ohne Inhalte zulassen.
        #[arg(long, conflicts_with = "context")]
        export: bool,
        /// Höchstzahl aller Ereignisse, die während der Freigabe erfasst werden.
        #[arg(long, requires = "capture", value_parser = clap::value_parser!(u16).range(1..=512))]
        max_events: Option<u16>,
        /// Höchstgröße aller Ereignisse, die während der Freigabe erfasst werden, in Byte.
        #[arg(
            long,
            requires = "capture",
            value_parser = clap::value_parser!(u32).range(128..=65536)
        )]
        max_bytes: Option<u32>,
    },
}

impl Args {
    pub(crate) fn is_interactive(&self) -> bool {
        matches!(
            self.action,
            Action::Invite
                | Action::Allow { .. }
                | Action::Trace { .. }
                | Action::Logs { follow: true, .. }
                | Action::Tui { .. }
                | Action::Compare { .. }
                | Action::Bundle { .. }
        )
    }
}

fn terminal() -> Result<(), String> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    Err("Für diese Diagnose ist ein interaktives Terminal erforderlich.".into())
}

fn confirm(message: &str) -> Result<(), String> {
    terminal()?;
    let mut line = String::new();
    writeln!(
        io::stdout(),
        "{message}\nZum Bestätigen „freigeben“ eingeben."
    )
    .map_err(|_| DISABLED)?;
    io::stdin()
        .lock()
        .take(32)
        .read_line(&mut line)
        .map_err(|_| DISABLED)?;
    if line.trim_end_matches(['\n', '\r']) == "freigeben" && line.ends_with('\n') {
        Ok(())
    } else {
        Err("Diagnose abgebrochen.".into())
    }
}

fn rights_text(language: UiLanguage, rights: DiagnosticRights) -> String {
    let granted: Vec<_> = [
        (
            rights.read,
            tr_for(language, "personal.endpoint_right_read", "read"),
        ),
        (
            rights.subscribe,
            tr_for(language, "personal.endpoint_right_subscribe", "subscribe"),
        ),
        (
            rights.capture,
            tr_for(language, "personal.endpoint_right_capture", "capture"),
        ),
        (
            rights.export,
            tr_for(language, "personal.endpoint_right_export", "export"),
        ),
        (
            rights.action,
            tr_for(language, "personal.endpoint_right_action", "act"),
        ),
    ]
    .into_iter()
    .filter_map(|(granted, name)| granted.then_some(name))
    .collect();
    format!(
        "{} {}",
        tr_for(language, "personal.endpoint_rights", "Rights"),
        granted.join(", ")
    )
}

/// `None` means that the viewer did not state a purpose.
fn purpose_text(language: UiLanguage, purpose: Option<CapturePurpose>) -> &'static str {
    match purpose {
        Some(CapturePurpose::Stalled) => tr_for(
            language,
            "personal.endpoint_purpose_stalled",
            "stalled work",
        ),
        Some(CapturePurpose::Slow) => {
            tr_for(language, "personal.endpoint_purpose_slow", "slow response")
        }
        Some(CapturePurpose::Connection) => tr_for(
            language,
            "personal.endpoint_purpose_connection",
            "connection problem",
        ),
        Some(CapturePurpose::Other) => tr_for(language, "personal.endpoint_purpose_other", "other"),
        None => tr_for(language, "personal.endpoint_purpose_unstated", "not stated"),
    }
}

fn budget_text(language: UiLanguage, max_events: u16, max_bytes: u32) -> String {
    tr_args_for(
        language,
        "personal.endpoint_budget",
        "Recording limit {events} events, {bytes} bytes",
        &[
            ("events", &max_events.to_string()),
            ("bytes", &max_bytes.to_string()),
        ],
    )
}

/// `session` means that the grant covers a server session. Its inspection
/// tells more than the events of a phone, which never answers one.
fn terms_text(language: UiLanguage, terms: &GrantTerms, session: bool) -> String {
    let data = match (terms.sensitivity, session) {
        (DiagnosticSensitivity::Status, true) => tr_for(
            language,
            "personal.endpoint_data_session_status",
            "states, current stage, model request, pending approval (kind and ID), agent and job counts, timing",
        ),
        (DiagnosticSensitivity::Progress, true) => tr_for(
            language,
            "personal.endpoint_data_session_progress",
            "states, current stage, model request, pending approval (kind and ID), agent and job counts, timing and recorded progress stages",
        ),
        (DiagnosticSensitivity::Status, false) => tr_for(
            language,
            "personal.endpoint_data_status",
            "states and timing",
        ),
        (DiagnosticSensitivity::Progress, false) => tr_for(
            language,
            "personal.endpoint_data_progress",
            "states, timing and progress stages",
        ),
    };
    let destinations: Vec<_> = terms
        .destinations
        .iter()
        .map(|destination| match destination {
            DiagnosticDestination::Viewer => tr_for(
                language,
                "personal.endpoint_destination_viewer",
                "the viewing device",
            ),
            DiagnosticDestination::File => tr_for(
                language,
                "personal.endpoint_destination_file",
                "a saved file",
            ),
        })
        .collect();
    let mut text = format!(
        "{} · {} {data} · {} {}",
        rights_text(language, terms.rights),
        tr_for(language, "personal.endpoint_data", "Data"),
        tr_for(language, "personal.endpoint_destinations", "May go to"),
        destinations.join(", ")
    );
    if terms.rights.capture {
        text.push_str(" · ");
        text.push_str(&budget_text(language, terms.max_events, terms.max_bytes));
    }
    text
}

fn no_subscribe(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "personal.endpoint_no_subscribe",
        "This grant does not allow subscriptions.",
    )
}

fn no_capture(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "personal.endpoint_no_capture",
        "This grant does not allow recordings.",
    )
}

pub(crate) fn random_id() -> Result<u64, String> {
    let mut bytes = [0; 8];
    loop {
        getrandom::fill(&mut bytes).map_err(|_| DISABLED)?;
        let value = u64::from_le_bytes(bytes);
        if value > 0 {
            return Ok(value);
        }
    }
}

pub(crate) fn invitation() -> Result<u64, String> {
    const RANGE: u64 = 9_000_000_000_000_000;
    loop {
        let n = random_id()? - 1;
        if n < u64::MAX - u64::MAX % RANGE {
            return Ok(1_000_000_000_000_000 + n % RANGE);
        }
    }
}

/// Exactly what the operator of this server has chosen. Nothing here is on by
/// default except reading and subscribing.
fn chosen_terms(
    capture: bool,
    subscribe: bool,
    export: bool,
    max_events: Option<u16>,
    max_bytes: Option<u32>,
) -> GrantTerms {
    let mut terms = GrantTerms::legacy(capture);
    terms.rights.subscribe = subscribe;
    if export {
        terms.rights.export = true;
        terms.destinations.push(DiagnosticDestination::File);
    }
    terms.max_events = max_events.unwrap_or(terms.max_events);
    terms.max_bytes = max_bytes.unwrap_or(terms.max_bytes);
    terms
}

pub(crate) fn run(global: &GlobalArgs, args: Args) -> Result<(), String> {
    if args.is_interactive() {
        terminal()?;
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global.profile.as_ref().is_some_and(|p| p != &profile) {
        return Err(DISABLED.into());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| DISABLED)?;
    runtime.block_on(async {
        match (args.action, args.host) {
            (
                Action::Allow {
                    device,
                    session,
                    seconds,
                    capture,
                    context,
                    no_subscribe,
                    export,
                    max_events,
                    max_bytes,
                },
                None,
            ) => {
                let terms = (!context)
                    .then(|| chosen_terms(capture, !no_subscribe, export, max_events, max_bytes));
                server::allow(&home, &profile, device, session, seconds, terms).await
            }
            (Action::Allow { .. }, Some(_)) => {
                Err("Freigaben erfolgen am lokalen Server ohne --host.".into())
            }
            (action, Some(alias)) => {
                client::run(&home, &alias, action, Printer::new(global.output())).await
            }
            (_, None) => Err("Bitte den eingerichteten Onion-Alias mit --host angeben.".into()),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(line: &str) -> Option<Action> {
        let words = std::iter::once("diagnose").chain(line.split_whitespace());
        Cli::try_parse_from(words).ok().map(|cli| cli.args.action)
    }

    #[test]
    fn a_bundle_names_its_file_and_its_captures() {
        let line = "bundle --device x --output report.json --capture 7 --capture 8";
        assert!(matches!(
            parse(line),
            Some(Action::Bundle { output, capture, seconds: 120, .. })
                if output.as_os_str() == "report.json" && capture == [7, 8]
        ));
        for wrong in [
            "bundle --device x",
            "bundle --device x --output report.json --capture 0",
            "bundle --device x --output report.json --seconds 9",
        ] {
            assert!(parse(wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn export_is_granted_only_with_its_own_flag() {
        let line = "allow --device x --session y --seconds 60";
        assert!(matches!(
            parse(line),
            Some(Action::Allow { export: false, .. })
        ));
        assert!(matches!(
            parse(&format!("{line} --export")),
            Some(Action::Allow { export: true, .. })
        ));
        assert!(parse(&format!("{line} --export --context")).is_none());

        for capture in [false, true] {
            let without = chosen_terms(capture, true, false, None, None);
            assert_eq!(without, GrantTerms::legacy(capture));
            let with = chosen_terms(capture, true, true, None, None);
            assert!(with.valid() && with.rights.export);
            let language = UiLanguage::English;
            assert!(!terms_text(language, &without, true).contains("a saved file"));
            assert!(terms_text(language, &with, true).contains("a saved file"));
        }
    }
}
