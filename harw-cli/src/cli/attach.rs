//! Grammatik von `harw attach` (W00 W04/W06, Scope S09).

use std::path::PathBuf;

use clap::{Args, ValueHint};

/// Argumente von `harw attach`: an eine laufende Host-Sitzung anhängen.
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// Sitzungs-ID oder Präfix; ohne Angabe wird die Sitzungsliste des Hosts
    /// angeboten.
    #[arg(value_name = "SESSION", value_hint = ValueHint::Other)]
    pub session: Option<String>,
    /// Sitzungen des aktuellen Arbeitsverzeichnisses ohne Socket im lokalen Prozess öffnen.
    #[arg(long, conflicts_with_all = ["socket", "host", "rollover_preflight", "rollover_recover", "rollover_fetch"])]
    pub in_process: bool,
    /// Lokalen Host-Socket (AF_UNIX) statt des Standard-Sockets verwenden.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath, conflicts_with = "host")]
    pub socket: Option<PathBuf>,
    /// Alias eines Own-Cloud-Hosts. Ein interaktives Terminal öffnet die Vollbildansicht.
    #[arg(long, value_name = "ALIAS", value_hint = ValueHint::Other)]
    pub host: Option<String>,
    /// Liest den Rotationsstand des ausdrücklich verwalteten Onion-Alias.
    #[arg(long, requires = "host", conflicts_with = "session")]
    pub rollover_preflight: bool,
    /// Übernimmt signierte Onion-Rotationsschritte aus einer lokalen Datei.
    #[arg(long, value_name = "FILE", value_hint = ValueHint::FilePath, requires = "host", conflicts_with_all = ["session", "rollover_preflight"])]
    pub rollover_recover: Option<PathBuf>,
    /// Holt signierte Onion-Rotationsschritte vom fest hinterlegten Wiederherstellungsdienst.
    #[arg(long, requires = "host", conflicts_with_all = ["session", "rollover_preflight", "rollover_recover"])]
    pub rollover_fetch: bool,
}
