//! A chat of several questions that exists only in this process. It opens no
//! memory store and leaves no revision, turn, receipt or transcript behind.
//! The conversation is written to the terminal only, never to stdout.

use std::{
    collections::VecDeque,
    io::{self, BufRead as _, IsTerminal as _, Write as _},
    path::PathBuf,
    sync::Arc,
};

use harw_memory::routing::{
    MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope, ProcessorDestination,
    RemoteProcessingAuthority, RemoteProcessor, validate_memory_processing,
};
use harw_runtime::model::PersonalWorkAdmission;
use harw_types::{ModelId, ProviderId};

use super::super::{MAX_STDIN_BYTES, valid_fact_body};
use super::*;
use inference::{MAX_INPUT, Resolved};

const LOCAL_GGUF: &str = "local-gguf";
const THIS_PROCESS: &str = "this-process";
const MAX_EXCHANGES: usize = 20;
const HOSTED: &str = "Ein temporärer Chat braucht --memory-mode local oder private.";
const NO_MUTATION: &str =
    "Ein temporärer Chat speichert nichts und akzeptiert keine Änderungs-ID oder Bestätigung.";
const NO_TERMINAL: &str = "Ein temporärer Chat braucht ein interaktives Terminal.";
const TERMINAL_LOST: &str =
    "Das Terminal ist nicht mehr verfügbar. Der temporäre Chat ist beendet.";
const UNREADABLE: &str = "Die Eingabe ist nicht lesbar. Der temporäre Chat ist beendet.";
const REFUSED_ROUTE: &str = "Dieses Modell ist für einen temporären Chat nicht zugelassen.";
const BAD_QUESTION: &str =
    "Nicht gesendet. Die Frage muss lesbarer Text ohne Zugangsdaten sein, höchstens 3 KiB.";
const TOO_LONG: &str = "Nicht gesendet. Die Frage ist zu lang.";
const CHANGED: &str =
    "Modell, Anbieter oder Berechtigung hat sich geändert. Der temporäre Chat ist beendet.";
const NO_ANSWER: &str = "Keine vollständige Antwort. Die Frage kann den Anbieter erreicht haben \
und wird nicht erneut gesendet. Sie gehört nicht zum weiteren Gespräch.";

#[derive(Clone, Debug, Args, Serialize)]
pub(super) struct Temporary {
    /// Installierter Provider oder local-gguf für Inferenz im Prozess.
    #[arg(long = "provider-id")]
    pub(super) provider: String,
    /// Installierte Modell-ID, für local-gguf der Name ohne Dateiendung.
    #[arg(long = "model-id")]
    pub(super) model: String,
    /// Nur im Modus local. Erlaubt die Übermittlung an genau diesen API-Anbieter.
    #[arg(long)]
    pub(super) allow_api: bool,
}

/// One complete answer. No `Debug`: private text.
pub(super) struct Reply {
    pub(super) text: Zeroizing<String>,
    /// Oldest exchanges dropped since the last answer.
    pub(super) forgotten: usize,
}

pub(super) enum Refused {
    /// The conversation is forgotten and must not go on.
    Ended(&'static str),
    /// Only this question has no answer.
    Retry(&'static str),
}

struct Exchange {
    question: Zeroizing<String>,
    answer: Zeroizing<String>,
}

#[derive(Default)]
struct History {
    exchanges: VecDeque<Exchange>,
    /// Dropped, but not reported with an answer yet.
    forgotten: usize,
}

#[derive(Serialize)]
struct Sent<'a> {
    question: &'a str,
    answer: &'a str,
}

/// Same shape as a stored local question, without any evidence.
#[derive(Serialize)]
struct Prompt<'a> {
    evidence: [&'a str; 0],
    previous_exchanges: Vec<Sent<'a>>,
    question: &'a str,
}

impl History {
    /// Drops the oldest exchanges until the rendered request fits. `None` if
    /// the question alone is too long.
    fn render(&mut self, question: &str) -> Option<Zeroizing<String>> {
        loop {
            let rendered = self.rendered(question)?;
            if rendered.len() <= MAX_INPUT && self.exchanges.len() <= MAX_EXCHANGES {
                return Some(rendered);
            }
            self.exchanges.pop_front()?;
            self.forgotten += 1;
        }
    }

    fn rendered(&self, question: &str) -> Option<Zeroizing<String>> {
        let previous_exchanges = self
            .exchanges
            .iter()
            .map(|exchange| Sent {
                question: exchange.question.as_str(),
                answer: exchange.answer.as_str(),
            })
            .collect();
        serde_json::to_string(&Prompt {
            evidence: [],
            previous_exchanges,
            question,
        })
        .ok()
        .map(Zeroizing::new)
    }

    fn clear(&mut self) {
        self.exchanges.clear();
        self.forgotten = 0;
    }
}

/// The conversation with one pinned model. Nothing in it is ever written.
pub(super) struct Engine {
    home: PathBuf,
    route: Arc<Resolved>,
    admission: PersonalWorkAdmission,
    history: History,
}

impl Engine {
    /// `admission` is asked before every request whether the owner may still
    /// use this device.
    pub(super) fn new(
        home: &Path,
        route: Resolved,
        mode: Mode,
        admission: PersonalWorkAdmission,
    ) -> Result<Self, String> {
        authorize(&route, mode)?;
        Ok(Self {
            home: home.to_owned(),
            route: Arc::new(route),
            admission,
            history: History::default(),
        })
    }

    pub(super) fn ask(&mut self, text: &str) -> Result<Reply, Refused> {
        if text.len() > MAX_STDIN_BYTES || !valid_fact_body(text) {
            return Err(Refused::Retry(BAD_QUESTION));
        }
        if !self.route.current(&self.home) || !(self.admission)() {
            self.clear();
            return Err(Refused::Ended(CHANGED));
        }
        let prompt = self.history.render(text).ok_or(Refused::Retry(TOO_LONG))?;
        let live: PersonalWorkAdmission = {
            let home = self.home.clone();
            let route = Arc::clone(&self.route);
            let admission = Arc::clone(&self.admission);
            Arc::new(move || route.current(&home) && admission())
        };
        // The text of that error speaks of a reservation, which does not exist here.
        let answer = self
            .route
            .infer(&self.home, &prompt, false, live)
            .map_err(|_| Refused::Retry(NO_ANSWER))?;
        self.history.exchanges.push_back(Exchange {
            question: Zeroizing::new(text.to_owned()),
            answer: answer.clone(),
        });
        Ok(Reply {
            text: answer,
            forgotten: std::mem::take(&mut self.history.forgotten),
        })
    }

    pub(super) fn clear(&mut self) {
        self.history.clear();
    }
}

/// The shared processing rule for a conversation without any stored source.
fn authorize(route: &Resolved, mode: Mode) -> Result<(), String> {
    let refused = || REFUSED_ROUTE.to_owned();
    if mode == Mode::Hosted {
        return Err(HOSTED.into());
    }
    let shown = serde_json::to_value(&route.destination).map_err(|_| refused())?;
    let field = |name: &str| shown[name].as_str().unwrap_or_default().to_owned();
    let provider = ProviderId::try_from_str(field("provider")).map_err(|_| refused())?;
    let model = ModelId::try_from_str(field("model")).map_err(|_| refused())?;
    let binding = digest(&route.destination)
        .map_err(|_| refused())?
        .to_string();
    let source = MemorySpaceRef {
        scope: MemoryStorageScope::Ephemeral,
        owner: "local-owner",
        space: "temporary-chat",
        storage_node: THIS_PROCESS,
    };
    let embedded = provider.as_str() == LOCAL_GGUF;
    let checked = if embedded || mode == Mode::Private {
        validate_memory_processing(
            source,
            THIS_PROCESS,
            MemoryProcessingMode::LocalOnly,
            if embedded {
                ProcessorDestination::InProcess
            } else {
                ProcessorDestination::RemoteInference(RemoteProcessor {
                    route: &binding,
                    provider: &provider,
                    model: &model,
                })
            },
            None,
        )
    } else {
        let processor = RemoteProcessor {
            route: &binding,
            provider: &provider,
            model: &model,
        };
        let authority =
            RemoteProcessingAuthority::from_verified_route(source, THIS_PROCESS, processor);
        validate_memory_processing(
            source,
            THIS_PROCESS,
            MemoryProcessingMode::PermitAuthorizedRemoteInference,
            ProcessorDestination::RemoteInference(processor),
            Some(&authority),
        )
    };
    checked.map_err(|_| refused())
}

pub(super) fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    args: &SpaceArgs,
    query: &Temporary,
) -> Result<Value, String> {
    if args.mode == Mode::Hosted {
        return Err(HOSTED.into());
    }
    if args.mutation_id.is_some() || args.confirm.is_some() {
        return Err(NO_MUTATION.into());
    }
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(NO_TERMINAL.into());
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device).map_err(|_| "Ungültige Geräte-ID.")?;
    let mode = args.mode;
    let owner = {
        let home = home.clone();
        let instance = instance.map(str::to_owned);
        let action = query.clone();
        // Reads the installed identity only. No store is opened.
        move || {
            local::with_live(
                &home,
                &device,
                instance.as_deref(),
                mode,
                &Action::Temporary(action.clone()),
                |_, _, _, check| check(),
            )
        }
    };
    owner()?;
    let route = Resolved::select(&home, mode, &query.provider, &query.model, query.allow_api)?;
    let processor = serde_json::to_value(&route.destination)
        .map_err(|_| "Die Modellroute ist nicht darstellbar.")?;
    let mut engine = Engine::new(&home, route, mode, Arc::new(move || owner().is_ok()))?;
    introduce(mode, &processor, query)?;
    let answers = converse(&mut engine)?;
    Ok(json!({
        "state": "ended", "mode": mode, "processor": processor,
        "answers": answers, "stored": false,
    }))
}

fn say(text: &str) -> Result<(), String> {
    let mut terminal = io::stderr().lock();
    terminal
        .write_all(text.as_bytes())
        .and_then(|()| terminal.flush())
        .map_err(|_| TERMINAL_LOST.to_owned())
}

/// Shown before the first question can be typed.
fn introduce(mode: Mode, processor: &Value, query: &Temporary) -> Result<(), String> {
    let field = |name: &str| processor[name].as_str().unwrap_or("unbekannt");
    let mode = match mode {
        Mode::Private => "private",
        Mode::Local | Mode::Hosted => "local",
    };
    let place = if query.provider == LOCAL_GGUF {
        "Das Modell läuft in diesem Programm. Kein Text verlässt dieses Gerät.".to_owned()
    } else {
        format!(
            "Jede Frage geht mit dem bisherigen Gespräch an {}. Was der Anbieter aufbewahrt, \
             bestimmt dein Konto dort.",
            field("endpoint")
        )
    };
    say(&format!(
        "Temporärer Chat\n\
         Modus: {mode}\n\
         Provider: {}\n\
         Modell: {}\n\
         Ziel: {}\n\n\
         {place}\n\
         Harw speichert dieses Gespräch nicht und merkt sich nichts daraus. Es endet mit diesem \
         Programm, auch bei Strg-C. Der Text bleibt im Verlauf deines Terminals sichtbar, bis du \
         ihn dort löschst.\n\n\
         Eine leere Zeile sendet. /clear vergisst das bisherige Gespräch, /exit beendet.\n",
        field("provider"),
        field("model"),
        field("endpoint"),
    ))
}

/// Several lines are one question, so a pasted paragraph is sent once.
fn converse(engine: &mut Engine) -> Result<u64, String> {
    let mut answers = 0_u64;
    let mut question = Zeroizing::new(String::with_capacity(2 * MAX_STDIN_BYTES));
    let mut line = Zeroizing::new(String::with_capacity(2 * MAX_STDIN_BYTES));
    let mut input = io::stdin().lock();
    say("\n> ")?;
    loop {
        line.clear();
        // An unsent question is dropped at the end of the input.
        if input.read_line(&mut line).map_err(|_| UNREADABLE)? == 0 {
            say("\nTemporärer Chat beendet.\n")?;
            return Ok(answers);
        }
        let typed = line.trim_end_matches(['\r', '\n']);
        if question.is_empty() {
            match typed.trim() {
                "" => {
                    say("> ")?;
                    continue;
                }
                "/exit" => {
                    say("Temporärer Chat beendet.\n")?;
                    return Ok(answers);
                }
                "/clear" => {
                    engine.clear();
                    say("Das bisherige Gespräch ist vergessen.\n\n> ")?;
                    continue;
                }
                _ => {}
            }
        }
        if !typed.trim().is_empty() {
            if !question.is_empty() {
                question.push('\n');
            }
            question.push_str(typed);
            continue;
        }
        say("Antwort läuft …\n")?;
        match engine.ask(&question) {
            Ok(reply) => {
                answers = answers.saturating_add(1);
                if reply.forgotten > 0 {
                    say(&format!(
                        "[Älteste Fragen mit Antwort nicht mehr mitgesendet: {}]\n",
                        reply.forgotten
                    ))?;
                }
                say("\n")?;
                say(&reply.text)?;
                say("\n")?;
            }
            Err(Refused::Retry(reason)) => say(&format!("{reason}\n"))?,
            Err(Refused::Ended(reason)) => {
                say(&format!("{reason}\n"))?;
                return Ok(answers);
            }
        }
        question.clear();
        say("\n> ")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn exchange(question: &str, answer: &str) -> Exchange {
        Exchange {
            question: Zeroizing::new(question.to_owned()),
            answer: Zeroizing::new(answer.to_owned()),
        }
    }

    #[test]
    fn a_request_holds_the_question_and_the_previous_exchanges() -> TestResult {
        let mut history = History::default();
        history.exchanges.push_back(exchange("First", "One"));
        let rendered = history.render("Second").ok_or("not rendered")?;
        let prompt: Value = serde_json::from_str(&rendered)?;
        assert_eq!(
            prompt,
            json!({"evidence": [], "question": "Second",
                "previous_exchanges": [{"question": "First", "answer": "One"}]})
        );
        assert_eq!(history.forgotten, 0);
        Ok(())
    }

    #[test]
    fn the_rendered_size_bounds_the_history() -> TestResult {
        let mut history = History::default();
        // Every quote takes two bytes in the request.
        history.exchanges.extend([
            exchange("oldest", &"\"".repeat(4 * 1024)),
            exchange("middle", &"\"".repeat(2 * 1024)),
            exchange("newest", "short"),
        ]);
        let rendered = history.render("Next").ok_or("not rendered")?;
        assert!(rendered.len() <= MAX_INPUT);
        assert!(!rendered.contains("oldest") && rendered.contains("middle"));
        assert_eq!((history.exchanges.len(), history.forgotten), (2, 1));

        history
            .exchanges
            .extend((0..MAX_EXCHANGES).map(|_| exchange("q", "a")));
        assert!(history.render("Next").is_some());
        assert_eq!(
            (history.exchanges.len(), history.forgotten),
            (MAX_EXCHANGES, 3)
        );
        history.clear();
        assert!(history.exchanges.is_empty() && history.forgotten == 0);
        assert!(history.render(&"x".repeat(MAX_INPUT)).is_none());
        Ok(())
    }

    #[test]
    fn hosted_mode_mutations_and_confirmations_are_refused() {
        let query = || Temporary {
            provider: LOCAL_GGUF.into(),
            model: "fixture".into(),
            allow_api: false,
        };
        let refusal = |mode, mutation_id: Option<&str>, confirm: Option<String>| {
            let args = SpaceArgs {
                mode,
                mutation_id: mutation_id.map(str::to_owned),
                confirm,
                action: Action::Temporary(query()),
            };
            // Through the ordinary entry point, which must not read stdin.
            super::super::run(&GlobalArgs::default(), "device", None, &args, || {
                panic!("a temporary chat never reads a body")
            })
            .err()
        };
        assert_eq!(refusal(Mode::Hosted, None, None).as_deref(), Some(HOSTED));
        for mode in [Mode::Local, Mode::Private] {
            assert_eq!(
                refusal(mode, Some("change-1"), None).as_deref(),
                Some(NO_MUTATION)
            );
            assert_eq!(
                refusal(mode, None, Some("0".repeat(64))).as_deref(),
                Some(NO_MUTATION)
            );
        }
    }
}
