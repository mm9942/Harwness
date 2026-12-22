//! Private content and search terms use bounded UTF-8 standard input.

use clap::{Args, Subcommand, ValueEnum};
use harwness_sdk::{ASSISTANT_MEMORY_BYTES, ASSISTANT_PLANNING_TEXT_BYTES};

use super::super::notebook::arguments::read;
use super::{CHANGED, Change, Fact, Learn, Plan, Right, Timestamp};

#[derive(Debug, Args)]
pub(in super::super) struct Learning {
    #[command(subcommand)]
    action: Decision,
}

#[derive(Debug, Subcommand)]
enum Decision {
    /// Nur die aktuell prüfbaren, ausdrücklich freigegebenen Präferenzen auflisten.
    List,
    /// Genau einen Vorschlag aus der frischen Liste übernehmen.
    Approve {
        #[arg(long)]
        review: String,
    },
    /// Genau einen Vorschlag aus der frischen Liste ablehnen.
    Reject {
        #[arg(long)]
        review: String,
    },
}

impl Learning {
    pub(in super::super) fn command(self) -> Learn {
        match self.action {
            Decision::List => Learn::List,
            Decision::Approve { review } => Learn::Approve { review },
            Decision::Reject { review } => Learn::Reject { review },
        }
    }
}

#[derive(Debug, Args)]
pub(in super::super) struct Memory {
    #[command(subcommand)]
    action: MemoryAction,
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// Freigegebene Quellen und Auswahl ohne Inhalte prüfen.
    Overview,
    /// Nur Metadaten durchsuchen. Der Suchtext kommt optional von stdin.
    Search {
        #[arg(long)]
        filter_stdin: bool,
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Den genauen Eintrag aus einer freigegebenen Liste lesen.
    Get {
        #[arg(long)]
        space: String,
        #[arg(long)]
        fact: String,
        #[arg(long)]
        review: String,
    },
    /// Text von stdin für eine genaue Revision prüfen. Revision 0 legt neu an.
    Save(Record),
    /// Genau den ausgewählten Eintrag vergessen.
    Forget(Record),
    /// Die Leseliste und das Schreibziel vollständig ersetzen. Ohne Optionen wird die Auswahl geleert.
    Select {
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        write: Option<String>,
        #[command(flatten)]
        guard: Guard,
    },
    /// Genau eine vorhandene Freigabe mit deren eigener Revision widerrufen.
    Revoke {
        #[arg(long, value_enum)]
        right: Access,
        #[command(flatten)]
        record: Record,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Access {
    Read,
    Inference,
    Outreach,
}

#[derive(Debug, Args)]
struct Record {
    #[arg(long)]
    space: String,
    #[arg(long)]
    fact: String,
    #[command(flatten)]
    guard: Guard,
}

#[derive(Debug, Args)]
struct Guard {
    #[arg(long)]
    revision: u64,
    /// Freigabewert aus der aktuellen Übersicht oder Eintragszeile.
    #[arg(long)]
    review: String,
    /// Bestätigt genau die zuvor geprüfte Änderung.
    #[arg(long)]
    confirm: Option<String>,
}

impl Memory {
    pub(super) fn command(self) -> Result<(Fact, Option<String>, Option<String>), String> {
        let (action, guard) = match self.action {
            MemoryAction::Overview => return Ok((Fact::Overview, None, None)),
            MemoryAction::Search {
                filter_stdin,
                offset,
                review,
            } => {
                let query = if filter_stdin {
                    read(256)?.as_str().to_owned()
                } else {
                    String::new()
                };
                return Ok((Fact::Search { query, offset }, review, None));
            }
            MemoryAction::Get {
                space,
                fact,
                review,
            } => return Ok((Fact::Get { space, fact }, Some(review), None)),
            MemoryAction::Save(Record { space, fact, guard }) => (
                Fact::Save {
                    space,
                    fact,
                    expected: guard.revision,
                    text: read(ASSISTANT_MEMORY_BYTES)?.as_str().to_owned(),
                },
                guard,
            ),
            MemoryAction::Forget(Record { space, fact, guard }) => (
                Fact::Forget {
                    space,
                    fact,
                    expected: guard.revision,
                },
                guard,
            ),
            MemoryAction::Select { read, write, guard } => (
                Fact::Select {
                    read,
                    write,
                    expected: guard.revision,
                },
                guard,
            ),
            MemoryAction::Revoke {
                right,
                record: Record { space, fact, guard },
            } => (
                Fact::Revoke {
                    space,
                    fact,
                    expected: guard.revision,
                    right: match right {
                        Access::Read => Right::Read,
                        Access::Inference => Right::Inference,
                        Access::Outreach => Right::Outreach,
                    },
                },
                guard,
            ),
        };
        Ok((action, Some(guard.review), guard.confirm))
    }
}

#[derive(Debug, Args)]
pub(in super::super) struct Planning {
    #[command(subcommand)]
    action: PlanningAction,
}

#[derive(Debug, Subcommand)]
enum PlanningAction {
    /// Aktuelle genehmigte Ziele und Planaufgaben anzeigen.
    Inspect {
        #[arg(long, default_value_t = 0)]
        offset: u16,
        #[arg(long)]
        review: Option<String>,
    },
    /// Neue Zielbeschreibung aus einer einzelnen Zeile von stdin prüfen.
    EditGoal(PlanningEdit),
    /// Das ausgewählte Ziel als blockiert markieren.
    BlockGoal(PlanningEdit),
    /// Geänderte Aufgabenbeschreibung aus einer einzelnen Zeile von stdin prüfen.
    EditTask(PlanningEdit),
    /// Die Aufgabe im geprüften Plan als blockiert markieren.
    BlockTask(PlanningEdit),
}

#[derive(Debug, Args)]
struct PlanningEdit {
    #[arg(long)]
    id: String,
    /// Zielrevision oder bei einer Aufgabe die Revision des Plans.
    #[arg(long)]
    revision: u64,
    /// Freigabewert der Ziel- oder Aufgabenzeile.
    #[arg(long)]
    review: String,
    /// Einmalwerte aus der Vorschau. Die übrigen Daten bleiben exakt gleich.
    #[arg(long, requires = "until")]
    confirm: Option<String>,
    #[arg(long, requires = "confirm")]
    until: Option<String>,
}

impl Planning {
    pub(in super::super) fn command(self) -> Result<(Plan, Option<String>), String> {
        let input = || read(ASSISTANT_PLANNING_TEXT_BYTES).map(|s| s.as_str().to_owned());
        let (change, edit) = match self.action {
            PlanningAction::Inspect { offset, review } => {
                return Ok((Plan::Inspect { offset }, review));
            }
            PlanningAction::EditGoal(e) => (
                Change::EditGoal {
                    id: e.id.clone(),
                    expected: e.revision,
                    statement: input()?,
                },
                e,
            ),
            PlanningAction::BlockGoal(e) => (
                Change::BlockGoal {
                    id: e.id.clone(),
                    expected: e.revision,
                },
                e,
            ),
            PlanningAction::EditTask(e) => (
                Change::EditTask {
                    id: e.id.clone(),
                    expected: e.revision,
                    objective: input()?,
                },
                e,
            ),
            PlanningAction::BlockTask(e) => (
                Change::BlockTask {
                    id: e.id.clone(),
                    expected: e.revision,
                },
                e,
            ),
        };
        let action = match (edit.confirm, edit.until) {
            (None, None) => Plan::Preview { change },
            (Some(review), Some(until)) => Plan::Apply {
                change,
                review,
                review_until: until.parse::<Timestamp>().map_err(|_| CHANGED)?,
            },
            _ => return Err(CHANGED.into()),
        };
        Ok((action, Some(edit.review)))
    }
}
