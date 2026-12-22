//! Note bodies and private search terms enter only through bounded stdin.

use std::io::{IsTerminal as _, Read as _};

use clap::{Args, Subcommand};
use harwness_sdk::ASSISTANT_NOTE_BYTES;
use zeroize::Zeroizing;

use super::NotebookCommand;

#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Notizen anzeigen. Die private Suche liest bis zu 256 Byte von stdin.
    List {
        #[arg(long)]
        filter_stdin: bool,
        #[arg(long)]
        archived: bool,
        #[command(flatten)]
        page: Page,
    },
    /// Eine Notiz lesen und gegebenenfalls die Bearbeitungsfreigabe prüfen.
    Get {
        #[arg(long)]
        id: String,
    },
    /// Exakten Text von stdin speichern. Revision 0 legt eine neue Notiz an.
    Save(Edit),
    /// Eine ungeschützte Notiz einschließlich früherer Revisionen löschen.
    Delete(Edit),
    /// Termine mit der letzten verfügbaren Beobachtung lesen.
    Scheduled(Page),
}

#[derive(Debug, Args)]
struct Page {
    #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u16).range(0..=512))]
    offset: u16,
    /// Aktuelle Seitenreferenz für eine Folgeseite.
    #[arg(long)]
    review: Option<String>,
}

#[derive(Debug, Args)]
struct Edit {
    #[arg(long)]
    id: String,
    #[arg(long)]
    revision: u64,
    /// Für neue Notizen den Prüfwert aus list verwenden, sonst aus get.
    #[arg(long)]
    review: String,
    /// Nach der Vorschau mit unveränderten Daten bestätigen.
    #[arg(long)]
    confirm: Option<String>,
}

pub(in super::super) fn read(limit: usize) -> Result<Zeroizing<String>, String> {
    let input = std::io::stdin();
    if input.is_terminal() {
        return Err("Eingabe über stdin erforderlich.".to_owned());
    }
    bounded(input.lock(), limit)
}

fn bounded(input: impl std::io::Read, limit: usize) -> Result<Zeroizing<String>, String> {
    let mut text = Zeroizing::new(String::new());
    input
        .take(limit as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "Ungültige UTF-8-Eingabe.")?;
    if text.len() > limit || text.trim().is_empty() {
        return Err("Eingabe ist leer oder zu groß.".into());
    }
    Ok(text)
}

impl Arguments {
    pub(super) fn command(self) -> Result<(NotebookCommand, Option<String>), String> {
        let mut confirmation = None;
        let command = match self.operation {
            Operation::List {
                filter_stdin,
                archived,
                page,
            } => NotebookCommand::List {
                query: if filter_stdin {
                    read(256)?
                } else {
                    Zeroizing::default()
                },
                archived,
                offset: page.offset,
                review: page.review,
            },
            Operation::Get { id } => NotebookCommand::Get { id, review: None },
            Operation::Scheduled(page) => NotebookCommand::Scheduled {
                offset: page.offset,
                review: page.review,
            },
            Operation::Save(edit) => {
                confirmation = edit.confirm;
                NotebookCommand::Save {
                    id: edit.id,
                    expected: edit.revision,
                    text: read(ASSISTANT_NOTE_BYTES)?,
                    review: edit.review,
                }
            }
            Operation::Delete(edit) => {
                confirmation = edit.confirm;
                NotebookCommand::Delete {
                    id: edit.id,
                    expected: edit.revision,
                    review: edit.review,
                }
            }
        };
        Ok((command, confirmation))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_input_preserves_bytes_and_checks_bounds() -> Result<(), String> {
        let source = "  a\nß\n";
        assert_eq!(
            super::bounded(source.as_bytes(), source.len())?.as_str(),
            source
        );
        assert!(super::bounded(source.as_bytes(), source.len() - 1).is_err());
        assert!(super::bounded(&[0xff][..], 256).is_err());
        assert!(super::bounded(" \n".as_bytes(), 256).is_err());
        Ok(())
    }
}
