//! `harw uia local` and the entry of the assistant pane: the terminal view of
//! the conversations that stay on this device, over the local memory store.
//! No session, no host and no hosted driver is opened here.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::{Args, ValueEnum};
use harw_config::UiLanguage;
use harw_tui::{
    hosted::local as view,
    i18n::{tr_args_for, tr_for},
};

use super::own;
use crate::{
    cli::GlobalArgs, output::Printer, personal_uia_memory::local_conversations as service,
};

/// Eigene Gespräche mit der persönlichen UIA, die auf diesem Gerät bleiben.
#[derive(Debug, Args)]
pub struct LocalArgs {
    /// Eingetragenes Owner-Gerät, nur nötig auf dem Rechner der Assistenz.
    /// Mit `harw uia local-access enable` ist es schon festgelegt.
    #[arg(long, value_name = "DEVICE")]
    device: Option<String>,
    /// Assistenz, falls dieses Gerät mehrere kennt.
    #[arg(long, value_name = "ID")]
    instance: Option<String>,
    /// Ohne Angabe wählst du die Art des Gesprächs in der Ansicht.
    #[arg(long, value_enum)]
    mode: Option<Mode>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Mode {
    /// Bleibt auf diesem Gerät. Fragen dürfen an ein gewähltes API-Modell gehen.
    Local,
    /// Bleibt auf diesem Gerät und nutzt nur ein Modell in diesem Programm.
    Private,
    /// Wird nie gespeichert und endet mit dem Schließen.
    Temporary,
}

impl From<Mode> for view::LocalMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Local => Self::Local,
            Mode::Private => Self::Private,
            Mode::Temporary => Self::Temporary,
        }
    }
}

/// Runs the view until the owner leaves it. The thread must not drive a
/// runtime.
pub(crate) fn run(global: &GlobalArgs, args: LocalArgs) -> Result<(), String> {
    Printer::new(global.output()).require_text("harw uia local")?;
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_ref()
        .is_some_and(|expected| expected != &profile)
    {
        return Err(super::CHANGED.into());
    }
    let language = crate::onboarding::setup_language(&home)?;
    let stores = choose(&home, &profile, language, args.device, args.instance)?;
    view::run(language, Arc::new(stores), args.mode.map(Into::into))
}

/// Settles device and assistant before the view opens, because the view
/// itself cannot ask for them.
fn choose(
    home: &Path,
    profile: &str,
    language: UiLanguage,
    mut device: Option<String>,
    mut assistant: Option<String>,
) -> Result<Stores, String> {
    let known = service::assistants(home).map_err(|_| unreadable(language))?;
    let installed = known
        .iter()
        .any(|row| matches!(row.definition, service::LocalDefinition::Installed));
    // The owner already named both when they allowed the own conversation on
    // this server. A permission that does not hold is simply not used.
    if installed
        && device.is_none()
        && let Ok(Some(permit)) = own::Permit::read(home, profile, language)
        && assistant
            .as_deref()
            .is_none_or(|instance| permit.admits(instance))
    {
        let (owner, instance) = permit.local_owner();
        device = Some(owner);
        assistant.get_or_insert(instance);
    }
    if installed && device.is_none() {
        return Err(tr_for(
            language,
            "uia_local.cli_device",
            "This computer hosts the assistant. Name your enrolled owner device with --device, or allow the conversation once with harw uia local-access enable.",
        )
        .into());
    }
    if assistant.is_none() && known.len() > 1 {
        let list = known
            .iter()
            .map(|row| {
                let name = row.display_name.as_deref().unwrap_or(&row.instance);
                let mut line = format!("{name} · {}", row.host);
                if let Some(description) = &row.description {
                    line.push_str(" · ");
                    line.push_str(description);
                }
                let line = harw_tui::hosted::personal::single_line(&line);
                format!("\n  --instance {}  {line}", row.choice)
            })
            .collect::<String>();
        return Err(tr_args_for(
            language,
            "uia_local.cli_assistant",
            "This device knows several assistants. Name one:{list}",
            &[("list", &list)],
        ));
    }
    Ok(Stores {
        home: home.to_owned(),
        device,
        assistant,
    })
}

fn unreadable(language: UiLanguage) -> String {
    tr_for(
        language,
        "uia_local.cli_unreadable",
        "The local assistants of this device cannot be read. Nothing was changed.",
    )
    .to_owned()
}

/// Opens the local store of this device. Nothing is read before the owner
/// chooses a mode.
pub(in crate::attach_cmd::hosted) struct Stores {
    home: PathBuf,
    device: Option<String>,
    assistant: Option<String>,
}

impl Stores {
    /// For a view next to a hosted conversation.
    pub(in crate::attach_cmd::hosted) fn beside(
        home: PathBuf,
        owner: Option<(String, String)>,
    ) -> Arc<dyn view::LocalConnector> {
        let (device, assistant) = owner.unzip();
        Arc::new(Self {
            home,
            device,
            assistant,
        })
    }
}

impl view::LocalConnector for Stores {
    fn open(&self, mode: view::LocalMode) -> Result<Box<dyn view::LocalService>, view::LocalError> {
        let mut device = self.device.clone();
        let mut assistant = self.assistant.clone();
        if device.is_none()
            && let Ok(chosen) = choose(
                &self.home,
                &harw_home::active_profile_name(&self.home),
                UiLanguage::default(),
                None,
                assistant.clone(),
            )
        {
            device = chosen.device;
            assistant = chosen.assistant;
        }
        let mode = match mode {
            view::LocalMode::Local => service::LocalMode::Local,
            view::LocalMode::Private => service::LocalMode::Private,
            view::LocalMode::Temporary => service::LocalMode::Temporary,
        };
        let store = service::LocalConversations::open(
            &self.home,
            device.as_deref(),
            assistant.as_deref(),
            mode,
        )
        .map_err(error)?;
        Ok(Box::new(Opened {
            store,
            change: None,
            question: None,
        }))
    }
}

/// The opened store. The view shows copies of a review, and only the kept
/// original can be confirmed, exactly once.
struct Opened {
    store: service::LocalConversations,
    change: Option<service::LocalChangeReview>,
    question: Option<service::LocalReview>,
}

fn error(error: service::LocalError) -> view::LocalError {
    use service::LocalError as From;
    use view::LocalError as To;
    match error {
        From::NoAssistant => To::NoAssistant,
        From::DeviceRequired | From::AssistantRequired => To::NeedsChoice,
        From::NoModel => To::NoModel,
        From::Unsupported => To::Unsupported,
        From::Unavailable => To::Unavailable,
        From::Changed => To::Changed,
        From::Refused => To::Refused,
        From::Continuation => To::Continuation,
        From::Unreadable => To::Unreadable,
        From::TooLong => To::TooLong,
        From::Full => To::Full,
        From::Expired => To::Expired,
        From::Ended => To::Ended,
    }
}

fn mode(mode: service::LocalMode) -> view::LocalMode {
    match mode {
        service::LocalMode::Local => view::LocalMode::Local,
        service::LocalMode::Private => view::LocalMode::Private,
        service::LocalMode::Temporary => view::LocalMode::Temporary,
    }
}

fn shown(model: service::LocalModel) -> view::Processor {
    view::Processor {
        provider: model.provider,
        model: model.model,
        place: match model.place {
            service::LocalPlace::InProcess => view::Place::InProcess,
            service::LocalPlace::Api { endpoint } => view::Place::Api { endpoint },
        },
    }
}

fn chosen(processor: view::Processor) -> service::LocalModel {
    service::LocalModel {
        provider: processor.provider,
        model: processor.model,
        place: match processor.place {
            view::Place::InProcess => service::LocalPlace::InProcess,
            view::Place::Api { endpoint } => service::LocalPlace::Api { endpoint },
        },
    }
}

fn definition(definition: service::LocalDefinition) -> view::Definition {
    match definition {
        service::LocalDefinition::Installed => view::Definition::Installed,
        service::LocalDefinition::LastVerified(at) => view::Definition::LastVerified(at),
    }
}

fn transcript(transcript: service::LocalTranscript) -> view::Transcript {
    match transcript {
        service::LocalTranscript::Keep => view::Transcript::Keep,
        service::LocalTranscript::Days(days) => view::Transcript::Days(days),
        service::LocalTranscript::Off => view::Transcript::Off,
    }
}

fn used(record: &service::LocalRecordUse) -> view::RecordUse {
    view::RecordUse {
        space: record.space.clone(),
        fact: record.fact.clone(),
        revision: record.revision,
    }
}

fn effect(effect: &service::LocalEffect) -> view::Effect {
    use service::LocalEffect as From;
    use view::Effect as To;
    match effect {
        From::Reads { space } => To::Reads {
            space: space.clone(),
        },
        From::WritesTo { space, replaces } => To::WritesTo {
            space: space.clone(),
            replaces: replaces.clone(),
        },
        From::MaySave { space, until } => To::MaySave {
            space: space.clone(),
            until: *until,
        },
        From::MayRead { space, fact, until } => To::MayRead {
            space: space.clone(),
            fact: fact.clone(),
            until: *until,
        },
        From::ReadEnds => To::ReadEnds,
        From::RemovesRecords(count) => To::RemovesRecords(*count),
        From::RemovesTurns(count) => To::RemovesTurns(*count),
    }
}

fn change(change: &view::Change) -> service::LocalChange {
    use service::LocalChange as To;
    use view::Change as From;
    match change {
        From::CreateSpace { space } => To::CreateSpace {
            space: space.clone(),
        },
        From::Save {
            space,
            fact,
            expected,
            text,
        } => To::Save {
            space: space.clone(),
            fact: fact.clone(),
            expected: *expected,
            text: text.clone(),
        },
        From::Release { space, fact } => To::Release {
            space: space.clone(),
            fact: fact.clone(),
        },
        From::Forget {
            space,
            fact,
            expected,
        } => To::Forget {
            space: space.clone(),
            fact: fact.clone(),
            expected: *expected,
        },
    }
}

impl view::LocalService for Opened {
    fn summary(&mut self, thread: Option<&str>) -> Result<view::Summary, view::LocalError> {
        let now = self.store.summary(thread).map_err(error)?;
        Ok(view::Summary {
            host: now.host,
            assistant: now.assistant,
            definition: definition(now.definition),
            reads: now.reads,
            writes: now.writes,
            transcript: transcript(now.transcript),
        })
    }

    fn models(&mut self) -> Result<Vec<view::Processor>, view::LocalError> {
        let models = self.store.models().and_then(service::LocalModels::usable);
        Ok(models.map_err(error)?.into_iter().map(shown).collect())
    }

    fn threads(&mut self) -> Result<Vec<view::ThreadRow>, view::LocalError> {
        let rows = self.store.threads().map_err(error)?;
        Ok(rows
            .into_iter()
            .map(|row| view::ThreadRow {
                name: row.name,
                turns: row.turns,
                last: row.last,
            })
            .collect())
    }

    fn history(&mut self, thread: &str) -> Result<Vec<view::TurnRow>, view::LocalError> {
        let rows = self.store.history(thread).map_err(error)?;
        Ok(rows
            .into_iter()
            .map(|row| view::TurnRow {
                id: row.id,
                requested: row.requested,
                answered: row.answered,
                processor: shown(row.processor),
                previous: row.previous,
            })
            .collect())
    }

    fn turn(&mut self, id: &str) -> Result<view::Turn, view::LocalError> {
        let turn = self.store.turn(id).map_err(error)?;
        Ok(view::Turn {
            id: turn.id,
            question: turn.question,
            answer: turn.answer,
            records: turn.records.iter().map(used).collect(),
            remote: turn.remote,
        })
    }

    fn spaces(&mut self) -> Result<Vec<view::SpaceRow>, view::LocalError> {
        let rows = self.store.spaces().map_err(error)?;
        Ok(rows
            .into_iter()
            .map(|row| view::SpaceRow {
                name: row.name,
                online: row.online,
                read_only: row.read_only,
                reads: row.reads,
                writes: row.writes,
                records: row.records,
            })
            .collect())
    }

    fn records(&mut self, space: &str) -> Result<Vec<view::RecordRow>, view::LocalError> {
        let rows = self.store.records(space).map_err(error)?;
        Ok(rows
            .into_iter()
            .map(|row| view::RecordRow {
                fact: row.fact,
                revision: row.revision,
                updated: row.updated,
                access: match row.access {
                    service::LocalAccess::Until(until) => view::Access::Until(until),
                    service::LocalAccess::Closed => view::Access::Closed,
                },
            })
            .collect())
    }

    fn record(&mut self, space: &str, fact: &str) -> Result<view::Record, view::LocalError> {
        let record = self.store.record(space, fact).map_err(error)?;
        Ok(view::Record {
            space: record.space,
            fact: record.fact,
            revision: record.revision,
            updated: record.updated,
            text: record.text,
        })
    }

    fn review_change(
        &mut self,
        wanted: &view::Change,
    ) -> Result<view::ChangeReview, view::LocalError> {
        self.change = None;
        let review = self.store.review_change(change(wanted)).map_err(error)?;
        let shown = view::ChangeReview {
            id: review.id.clone(),
            confirmation: review.confirmation.clone(),
            effects: review.effects.iter().map(effect).collect(),
            expires_at: review.expires_at,
        };
        self.change = Some(review);
        Ok(shown)
    }

    fn apply_change(&mut self, _: view::Change, review: view::ChangeReview) -> view::Applied {
        // The kept review carries the text and the steps that were approved.
        let Some(kept) = self
            .change
            .take()
            .filter(|kept| kept.id == review.id && kept.confirmation == review.confirmation)
        else {
            return view::Applied::Refused(view::LocalError::Changed);
        };
        match self.store.apply_change(kept) {
            service::LocalApplied::Done => view::Applied::Done,
            service::LocalApplied::Refused(reason) => view::Applied::Refused(error(reason)),
            // Some of the listed effects are in place already.
            service::LocalApplied::Partly(_) | service::LocalApplied::Unknown => {
                view::Applied::Unknown
            }
        }
    }

    fn prepare(&mut self, question: view::Question) -> Result<view::Review, view::LocalError> {
        self.question = None;
        let review = self
            .store
            .prepare(service::LocalQuestion {
                thread: question.thread,
                text: question.text,
                records: question
                    .records
                    .into_iter()
                    .map(|record| service::LocalRecordUse {
                        space: record.space,
                        fact: record.fact,
                        revision: record.revision,
                    })
                    .collect(),
                previous: question.previous,
                processor: chosen(question.processor),
            })
            .map_err(error)?;
        let copy = view::Review {
            turn: review.turn.clone(),
            mode: mode(review.mode),
            thread: review.thread.clone(),
            question: review.question.clone(),
            records: review.records.iter().map(used).collect(),
            previous: review.previous.clone(),
            carried: review.carried,
            processor: shown(review.processor.clone()),
            expires_at: review.expires_at,
            transcript: transcript(review.transcript),
            stores_turn: review.stores_turn,
            confirmation: review.confirmation.clone(),
        };
        self.question = Some(review);
        Ok(copy)
    }

    fn confirm(&mut self, review: view::Review) -> view::Confirmed {
        let Some(kept) = self
            .question
            .take()
            .filter(|kept| kept.turn == review.turn && kept.confirmation == review.confirmation)
        else {
            return view::Confirmed::Refused(view::LocalError::Changed);
        };
        match self.store.confirm(kept) {
            service::LocalConfirmed::Answered(answer) => view::Confirmed::Answered(view::Answer {
                turn: answer.turn,
                text: answer.text,
                stored: answer.stored,
                forgotten: answer.forgotten,
            }),
            service::LocalConfirmed::Refused(reason) => view::Confirmed::Refused(error(reason)),
            service::LocalConfirmed::Used { answered, stored } => {
                view::Confirmed::Used { answered, stored }
            }
            service::LocalConfirmed::Unknown => view::Confirmed::Unknown,
        }
    }
}
