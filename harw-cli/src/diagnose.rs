//! Explicit, short-lived, operator-only endpoint diagnostics.

mod client;
pub(crate) use client::review::{AuthorizedEndpoint, OwnerRead, ReviewVisit};
mod console;
pub(crate) mod server;

use std::io::{self, BufRead, IsTerminal, Read, Write};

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
    /// Liest den Zustand einer eigenen freigegebenen Serversitzung.
    Session {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        session: String,
    },
    /// Öffnet die interaktive Ereignisansicht mit getrennten Abo- und Aufnahmefunktionen.
    Tui {
        #[command(flatten)]
        target: Target,
        /// Höchstdauer je Abo oder Erfassung.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=600))]
        seconds: u16,
    },
    /// Am Server eine eigene Sitzung für das registrierte Erstellergerät öffnen.
    /// Die Freigabe endet beim Schließen, mit Strg+C oder automatisch.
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
                },
                None,
            ) => server::allow(&home, &profile, device, session, seconds, capture, context).await,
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
