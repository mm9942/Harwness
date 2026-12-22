//! Note bodies and private search terms enter only through bounded stdin.
//! A review value from the complete notebook also selects its route.

use std::io::{IsTerminal as _, Read as _};

use clap::{Args, Subcommand, ValueEnum};
use harw_tui::hosted::personal::FullNote;
use harw_types::WorkId;
use harwness_sdk::{
    ASSISTANT_NOTE_BYTES, AssistantNotebook2Edit as Change, AssistantScheduleChoice,
};
use zeroize::Zeroizing;

use super::{NotebookCommand, full};

const STRUCTURED_BYTES: usize = 64 * 1024;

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
    /// Verweise einer Notiz auf andere Notizen und auf sie anzeigen.
    Related {
        #[arg(long)]
        id: String,
        /// Lesewert related_review aus get.
        #[arg(long)]
        review: String,
    },
    /// Exakten Text von stdin speichern. Revision 0 legt eine neue Notiz an.
    ///
    /// Ohne --structured bleiben Titel, Tags und Checkliste einer vorhandenen Notiz erhalten.
    Save {
        #[command(flatten)]
        edit: Edit,
        /// Vollständigen Inhalt als JSON mit text und optional title, tags und checklist lesen.
        #[arg(long)]
        structured: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Einen Eintrag der Checkliste abhaken.
    Check {
        #[command(flatten)]
        edit: Edit,
        /// Position ab 1.
        #[arg(long,value_parser=clap::value_parser!(u16).range(1..=64))]
        item: u16,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Eine Notiz anheften oder mit --undo lösen.
    Pin {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Eine Notiz archivieren oder mit --undo wieder öffnen.
    Archive {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Eine ungeschützte Notiz einschließlich früherer Revisionen löschen.
    Delete {
        #[command(flatten)]
        edit: Edit,
        #[command(flatten)]
        links: Links,
    },
    /// Termine mit der letzten verfügbaren Beobachtung lesen.
    Scheduled(Page),
    /// Läufe eines Termins lesen: was geprüft wurde, was sich änderte und was
    /// nicht geprüft werden konnte.
    Runs {
        /// Kennung des Termins aus scheduled.
        #[arg(long)]
        schedule: String,
        /// Letzter Lauf der vorigen Seite.
        #[arg(long, requires = "review")]
        after: Option<String>,
        /// Aktuelle Seitenreferenz für eine Folgeseite.
        #[arg(long)]
        review: Option<String>,
    },
    /// Das Ergebnis eines gezeigten Laufs einmal als Notiz speichern.
    SaveRun {
        #[arg(long)]
        schedule: String,
        #[arg(long)]
        run: String,
        /// Prüfwert dieses Laufs aus runs.
        #[arg(long)]
        review: String,
    },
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

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Linked {
    /// Beendet die verknüpften Termine dieser Notiz.
    Cancel,
    /// Behält sie mit dem geprüften Text bis zu ihrem Ende, auch wenn die Notiz gelöscht wird.
    Detach,
}

#[derive(Debug, Args)]
struct Links {
    /// Entscheidung für verknüpfte Termine. Ohne sie werden sie nur aufgelistet.
    #[arg(long, value_enum)]
    linked: Option<Linked>,
}

/// One reviewed change of a complete note.
pub(super) struct Input {
    pub(super) id: String,
    pub(super) expected: u64,
    pub(super) edit: InputEdit,
    pub(super) schedules: Option<AssistantScheduleChoice>,
    pub(super) review: String,
    pub(super) confirm: Option<String>,
}

pub(super) enum InputEdit {
    Exact(Change),
    /// Replaces only the text of an existing note.
    Text(Zeroizing<String>),
}

pub(super) enum Request {
    /// The command and the confirmation of its preview.
    Command(NotebookCommand, Option<String>),
    Change(Input),
}

impl Edit {
    fn change(self, edit: InputEdit, links: Links) -> Result<Request, String> {
        if !full::token(&self.review) {
            return Err(
                "Hierfür ist ein aktueller Prüfwert des vollständigen Notizbuchs aus list oder get nötig."
                    .into(),
            );
        }
        Ok(Request::Change(Input {
            id: self.id,
            expected: self.revision,
            edit,
            schedules: links.linked.map(|choice| match choice {
                Linked::Cancel => AssistantScheduleChoice::Cancel,
                Linked::Detach => AssistantScheduleChoice::Detach,
            }),
            review: self.review,
            confirm: self.confirm,
        }))
    }

    /// A change of the first notebook version keeps its earlier command line.
    fn first_version(&self, links: &Links) -> bool {
        !full::token(&self.review) && links.linked.is_none()
    }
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

fn work(id: &str) -> Result<WorkId, String> {
    WorkId::try_from_str(id).map_err(|_| "Ungültige Kennung des Laufs.".to_owned())
}

impl Arguments {
    pub(super) fn request(self) -> Result<Request, String> {
        let mut confirmation = None;
        let command = match self.operation {
            Operation::List {
                filter_stdin,
                archived,
                page,
            } => {
                let query = if filter_stdin {
                    read(256)?
                } else {
                    Zeroizing::default()
                };
                match page.review {
                    Some(review) if full::token(&review) => NotebookCommand::Full(FullNote::List {
                        query,
                        archived,
                        offset: page.offset,
                        review,
                    }),
                    review => NotebookCommand::List {
                        query,
                        archived,
                        offset: page.offset,
                        review,
                    },
                }
            }
            Operation::Get { id } => NotebookCommand::Get { id, review: None },
            Operation::Related { id, review } => {
                NotebookCommand::Full(FullNote::Related { id, review })
            }
            Operation::Scheduled(page) => NotebookCommand::Scheduled {
                offset: page.offset,
                review: page.review,
            },
            Operation::Runs {
                schedule,
                after,
                review,
            } => NotebookCommand::Runs {
                schedule,
                after: after.as_deref().map(work).transpose()?,
                review,
            },
            Operation::SaveRun {
                schedule,
                run,
                review,
            } => NotebookCommand::SaveRun {
                schedule,
                run: work(&run)?,
                review,
            },
            Operation::Save {
                edit,
                structured: true,
                links,
            } => {
                let body = read(STRUCTURED_BYTES)?;
                let content = serde_json::from_str(&body)
                    .map_err(|_| "Ungültiger strukturierter Notizinhalt.")?;
                return edit.change(InputEdit::Exact(Change::Save { content }), links);
            }
            Operation::Save { edit, links, .. } if !edit.first_version(&links) => {
                let text = read(ASSISTANT_NOTE_BYTES)?;
                return edit.change(InputEdit::Text(text), links);
            }
            Operation::Check {
                edit,
                item,
                undo,
                links,
            } => {
                let change = Change::Check {
                    index: item.saturating_sub(1),
                    done: !undo,
                };
                return edit.change(InputEdit::Exact(change), links);
            }
            Operation::Pin { edit, undo, links } => {
                return edit.change(InputEdit::Exact(Change::Pin { pinned: !undo }), links);
            }
            Operation::Archive { edit, undo, links } => {
                let change = Change::Archive { archived: !undo };
                return edit.change(InputEdit::Exact(change), links);
            }
            Operation::Delete { edit, links } if !edit.first_version(&links) => {
                return edit.change(InputEdit::Exact(Change::Delete {}), links);
            }
            Operation::Save { edit, .. } => {
                confirmation = edit.confirm;
                NotebookCommand::Save {
                    id: edit.id,
                    expected: edit.revision,
                    text: read(ASSISTANT_NOTE_BYTES)?,
                    review: edit.review,
                }
            }
            Operation::Delete { edit, .. } => {
                confirmation = edit.confirm;
                NotebookCommand::Delete {
                    id: edit.id,
                    expected: edit.revision,
                    review: edit.review,
                }
            }
        };
        Ok(Request::Command(command, confirmation))
    }
}

#[cfg(test)]
mod tests {
    use super::{Arguments, InputEdit, NotebookCommand, Request};
    use clap::Parser;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn request(line: &[&str]) -> Result<Request, String> {
        Line::try_parse_from([&["notebook"][..], line].concat())
            .map_err(|error| error.to_string())?
            .arguments
            .request()
    }

    #[test]
    fn the_review_value_selects_the_route_and_old_lines_keep_working() -> Result<(), String> {
        let exact = ["--id", "trip", "--revision", "2", "--review"];
        let line = |head: &[&'static str], review: &'static str, tail: &[&'static str]| {
            request(&[head, &exact, &[review], tail].concat())
        };
        assert!(matches!(
            line(&["delete"], "1.2.3.proof", &["--confirm", "seen"])?,
            Request::Command(NotebookCommand::Delete { expected: 2, .. }, Some(seen)) if seen == "seen"
        ));
        assert!(matches!(
            line(&["delete"], "n2.1.2.3.proof", &["--linked", "detach"])?,
            Request::Change(input) if input.schedules.is_some()
                && matches!(input.edit, InputEdit::Exact(super::Change::Delete {}))
        ));
        assert!(matches!(
            line(&["check", "--item", "1"], "n2.1.2.3.proof", &["--undo"])?,
            Request::Change(input) if matches!(
                input.edit,
                InputEdit::Exact(super::Change::Check { index: 0, done: false })
            )
        ));
        assert!(matches!(
            request(&["related", "--id", "trip", "--review", "n2.1.2.3.proof"])?,
            Request::Command(NotebookCommand::Full(super::FullNote::Related { id, .. }), None)
                if id == "trip"
        ));
        assert!(request(&["related", "--id", "trip"]).is_err());
        // A review of the first version never authorizes a complete change.
        assert!(line(&["delete"], "1.2.3.proof", &["--linked", "cancel"]).is_err());
        assert!(line(&["pin"], "1.2.3.proof", &[]).is_err());
        assert!(line(&["check", "--item", "0"], "n2.1.2.3.proof", &[]).is_err());
        Ok(())
    }

    #[test]
    fn runs_continue_and_save_only_with_the_value_of_their_page() -> Result<(), String> {
        assert!(matches!(
            request(&["runs", "--schedule", "watch"])?,
            Request::Command(NotebookCommand::Runs { schedule, after: None, review: None }, None)
                if schedule == "watch"
        ));
        let next = ["runs", "--schedule", "watch", "--after", "work:7"];
        assert!(request(&next).is_err());
        assert!(matches!(
            request(&[&next[..], &["--review", "1.2.3.proof"][..]].concat())?,
            Request::Command(
                NotebookCommand::Runs { after: Some(after), review: Some(review), .. },
                None,
            ) if after.as_str() == "work:7" && review == "1.2.3.proof"
        ));
        let save = ["save-run", "--schedule", "watch", "--run", "work:7"];
        assert!(request(&save).is_err());
        assert!(matches!(
            request(&[&save[..], &["--review", "1.2.3.proof"][..]].concat())?,
            Request::Command(NotebookCommand::SaveRun { schedule, run, review }, None)
                if schedule == "watch" && run.as_str() == "work:7" && review == "1.2.3.proof"
        ));
        let blank = ["save-run", "--schedule", "watch", "--run", " "];
        assert!(request(&[&blank[..], &["--review", "1.2.3.proof"][..]].concat()).is_err());
        Ok(())
    }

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
