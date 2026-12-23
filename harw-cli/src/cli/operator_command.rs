use clap::{Args, Subcommand};
use harwness_sdk::OperatorCommandReceipt;

#[derive(Debug, Args)]
pub struct OperatorCommandArgs {
    #[command(subcommand)]
    pub action: OperatorCommandAction,
}

#[derive(Debug, Args)]
pub struct OperatorCommandTarget {
    /// Expliziter Alias des gepinnten Onion-Knotens.
    #[arg(long)]
    pub host: String,
}

#[derive(Debug, Subcommand)]
pub enum OperatorCommandAction {
    /// Zeigt die freigegebenen festen Ausführungsprofile.
    Profiles {
        #[command(flatten)]
        target: OperatorCommandTarget,
    },
    /// Führt exakt den freigegebenen Argumentvektor aus.
    Run {
        #[command(flatten)]
        target: OperatorCommandTarget,
        /// Feste Ausführungsprofil-ID vom Ziel.
        #[arg(long)]
        execution_profile: String,
        /// Freigegebener Arbeitsverzeichnis-Selektor vom Ziel.
        #[arg(long)]
        workspace: String,
        /// Vollständiger Argumentvektor einschließlich des Programms nach `--`.
        #[arg(last = true, required = true, num_args = 1..=16)]
        argv: Vec<String>,
    },
    /// Führt einen Shell-Ausdruck aus, wenn der Operator des Ziels das erlaubt.
    /// Der vollständige Text muss vorher im Terminal bestätigt werden.
    Expression {
        #[command(flatten)]
        target: OperatorCommandTarget,
        /// Ausführungsprofil-ID für Shell-Ausdrücke vom Ziel.
        #[arg(long)]
        execution_profile: String,
        /// Angebotener Arbeitsverzeichnis-Selektor vom Ziel.
        #[arg(long)]
        workspace: String,
        /// Vollständiger Shell-Text als ein einziges Argument nach `--`.
        #[arg(last = true, required = true)]
        expression: String,
    },
    /// Liest den Status eines früheren Vorgangs auf demselben Knoten.
    Status {
        #[command(flatten)]
        target: OperatorCommandTarget,
        #[arg(value_parser = receipt)]
        receipt: OperatorCommandReceipt,
    },
    /// Fordert die Beendigung genau dieses Vorgangs an.
    Cancel {
        #[command(flatten)]
        target: OperatorCommandTarget,
        #[arg(value_parser = receipt)]
        receipt: OperatorCommandReceipt,
    },
}

impl OperatorCommandAction {
    pub(crate) fn host(&self) -> &str {
        match self {
            Self::Profiles { target }
            | Self::Run { target, .. }
            | Self::Expression { target, .. }
            | Self::Status { target, .. }
            | Self::Cancel { target, .. } => &target.host,
        }
    }
}

fn receipt(raw: &str) -> Result<OperatorCommandReceipt, String> {
    OperatorCommandReceipt::parse(raw).map_err(|error| error.to_string())
}
