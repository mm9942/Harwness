use clap::{Args, Subcommand};
use harw_session_remote::terminal::TerminalHandle;

#[derive(Debug, Args)]
pub struct TerminalArgs {
    /// Gepinnter Onion-Host-Alias.
    #[arg(long, value_name = "ALIAS")]
    pub host: String,
    #[command(subcommand)]
    pub action: TerminalAction,
}

#[derive(Debug, Subcommand)]
pub enum TerminalAction {
    /// Zeigt freigegebene Profile und bekannte Terminals.
    List {
        /// Sucht die Quittung zu einer vorherigen Startanfrage.
        #[arg(long, value_parser = request_id)]
        request_id: Option<String>,
    },
    /// Öffnet ein neues Terminal und wechselt zur Terminalansicht.
    Open {
        /// Explizites serverseitiges Ausführungsprofil.
        #[arg(long, value_name = "PROFILE")]
        execution_profile: String,
    },
    /// Hängt sich an die angegebene Generation eines vorhandenen Terminals an.
    Attach {
        #[arg(value_name = "ID:EPOCH", value_parser = handle)]
        terminal: TerminalHandle,
        /// Setzt Ausgabebytes ab diesem Offset in einer frischen Terminalansicht fort.
        #[arg(long, default_value_t = 0)]
        output_offset: u64,
    },
    /// Ermittelt den aktuellen Zustand und die aktuelle Generation.
    Status {
        #[arg(value_name = "ID:EPOCH", value_parser = handle)]
        terminal: TerminalHandle,
    },
    /// Fordert die Beendigung genau dieser Terminalgeneration an.
    Close {
        #[arg(value_name = "ID:EPOCH", value_parser = handle)]
        terminal: TerminalHandle,
    },
}

impl TerminalAction {
    pub(crate) const fn is_interactive(&self) -> bool {
        matches!(self, Self::Open { .. } | Self::Attach { .. })
    }
}

fn request_id(raw: &str) -> Result<String, String> {
    let handle = TerminalHandle {
        id: raw.into(),
        epoch: 1,
    };
    if handle.is_valid() {
        Ok(handle.id)
    } else {
        Err("Ungültige Terminal-Start-ID".into())
    }
}

fn handle(raw: &str) -> Result<TerminalHandle, String> {
    let (id, epoch) = raw
        .rsplit_once(':')
        .ok_or("Terminal-Referenz muss ID:EPOCH sein")?;
    let epoch = epoch.parse().map_err(|_| "Ungültige Terminalgeneration")?;
    let handle = TerminalHandle {
        id: id.into(),
        epoch,
    };
    if handle.is_valid() {
        Ok(handle)
    } else {
        Err("Ungültige Terminal-Referenz".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use clap::Parser as _;

    #[test]
    fn interactive_terminal_requires_an_explicit_host_and_execution_profile() {
        assert!(
            Cli::try_parse_from(["harw", "terminal", "open", "--execution-profile", "ops"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["harw", "terminal", "--host", "lab", "open"]).is_err());
        let cli = Cli::try_parse_from([
            "harw",
            "terminal",
            "--host",
            "lab",
            "open",
            "--execution-profile",
            "ops",
        ]);
        assert!(matches!(
            cli.map(|cli| cli.command),
            Ok(Some(Command::Terminal(TerminalArgs {
                action: TerminalAction::Open { .. },
                ..
            })))
        ));
    }

    #[test]
    fn close_requires_an_exact_well_formed_generation() {
        assert!(
            Cli::try_parse_from([
                "harw",
                "terminal",
                "--host",
                "lab",
                "close",
                "11111111111111111111111111111111:0"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "harw",
                "terminal",
                "--host",
                "lab",
                "close",
                "11111111111111111111111111111111:3"
            ])
            .is_ok()
        );
    }
}
