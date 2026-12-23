use std::sync::{Mutex, MutexGuard, PoisonError};

use crossterm::event::KeyEvent;
use jiff::SignedDuration;
use ratatui::{Terminal, backend::TestBackend};

use super::{
    composer::{Composer, Edit},
    screen::{Notice, Overlay, Page, Wait},
    *,
};
use crate::test_support::{TestError, TestResult, ctx, display_buffer_text};

const QUESTION: &str = "Which tea do I like?";
const ANSWER: &str = "You like green tea.";
const ENDPOINT: &str = "https://models.example";

#[derive(Clone, Copy)]
enum Outcome {
    Answered,
    Refused,
    Used,
    Unknown,
    /// An answer to another question.
    Stray,
    /// The worker ends in the middle of the call.
    Lost,
}

struct Stored {
    id: String,
    question: String,
    processor: Processor,
}

/// What the fake store returns. Tests change it while the view is open.
struct Plan {
    open: Option<LocalError>,
    definition: Definition,
    models: Vec<Processor>,
    spoil: fn(&mut Review),
    valid: SignedDuration,
    carried: u32,
    forgotten: u32,
    outcome: Outcome,
    change_unknown: bool,
    calls: Vec<&'static str>,
    prepared: u32,
    turns: Vec<Stored>,
}

type Shared = Arc<Mutex<Plan>>;

fn plan(shared: &Shared) -> MutexGuard<'_, Plan> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn private(value: &str) -> Private {
    Zeroizing::new(value.to_owned())
}

fn inside() -> Processor {
    Processor {
        provider: "local-gguf".into(),
        model: "small".into(),
        place: Place::InProcess,
    }
}

fn api() -> Processor {
    Processor {
        provider: "loopback".into(),
        model: "large".into(),
        place: Place::Api {
            endpoint: ENDPOINT.into(),
        },
    }
}

fn shared() -> Shared {
    Arc::new(Mutex::new(Plan {
        open: None,
        definition: Definition::Installed,
        models: vec![inside()],
        spoil: |_| {},
        valid: SignedDuration::from_secs(600),
        carried: 0,
        forgotten: 0,
        outcome: Outcome::Answered,
        change_unknown: false,
        calls: Vec::new(),
        prepared: 0,
        turns: Vec::new(),
    }))
}

struct Connector(Shared);

impl LocalConnector for Connector {
    fn open(&self, mode: LocalMode) -> Result<Box<dyn LocalService>, LocalError> {
        let mut state = plan(&self.0);
        state.calls.push("open");
        match state.open {
            Some(error) => Err(error),
            None => Ok(Box::new(Service {
                plan: Arc::clone(&self.0),
                mode,
            })),
        }
    }
}

struct Service {
    plan: Shared,
    mode: LocalMode,
}

impl Service {
    fn called(&self, name: &'static str) -> MutexGuard<'_, Plan> {
        let mut state = plan(&self.plan);
        state.calls.push(name);
        state
    }

    fn log(&self, name: &'static str) {
        plan(&self.plan).calls.push(name);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.log("closed");
    }
}

impl LocalService for Service {
    fn summary(&mut self, _thread: Option<&str>) -> Result<Summary, LocalError> {
        Ok(Summary {
            host: "workshop".into(),
            assistant: "Mara".into(),
            definition: self.called("summary").definition,
            reads: vec![private("home")],
            writes: None,
            transcript: Transcript::Keep,
        })
    }

    fn models(&mut self) -> Result<Vec<Processor>, LocalError> {
        Ok(self.called("models").models.clone())
    }

    fn threads(&mut self) -> Result<Vec<ThreadRow>, LocalError> {
        self.log("threads");
        Ok(vec![ThreadRow {
            name: private("art"),
            turns: 2,
            last: None,
        }])
    }

    fn history(&mut self, _thread: &str) -> Result<Vec<TurnRow>, LocalError> {
        Ok(self
            .called("history")
            .turns
            .iter()
            .map(|turn| TurnRow {
                id: turn.id.clone(),
                requested: Timestamp::now(),
                answered: true,
                processor: turn.processor.clone(),
                previous: None,
            })
            .collect())
    }

    fn turn(&mut self, id: &str) -> Result<Turn, LocalError> {
        self.called("turn")
            .turns
            .iter()
            .find(|turn| turn.id == id)
            .map(|turn| Turn {
                id: turn.id.clone(),
                question: private(&turn.question),
                answer: private(ANSWER),
                records: Vec::new(),
                remote: Vec::new(),
            })
            .ok_or(LocalError::Unreadable)
    }

    fn spaces(&mut self) -> Result<Vec<SpaceRow>, LocalError> {
        self.log("spaces");
        Ok(vec![SpaceRow {
            name: private("home\u{202e}"),
            online: true,
            read_only: false,
            reads: true,
            writes: false,
            records: None,
        }])
    }

    fn records(&mut self, _space: &str) -> Result<Vec<RecordRow>, LocalError> {
        self.log("records");
        Ok(vec![RecordRow {
            fact: private("tea"),
            revision: NonZeroU64::MIN,
            updated: Timestamp::now(),
            access: Access::Until(Timestamp::now() + SignedDuration::from_secs(3600)),
        }])
    }

    fn record(&mut self, space: &str, fact: &str) -> Result<Record, LocalError> {
        self.log("record");
        Ok(Record {
            space: private(space),
            fact: private(fact),
            revision: NonZeroU64::MIN,
            updated: Timestamp::now(),
            text: private("Green\u{1b}]52;c;x\u{7} tea\n"),
        })
    }

    fn review_change(&mut self, change: &Change) -> Result<ChangeReview, LocalError> {
        self.log("review_change");
        let expires_at = Timestamp::now() + SignedDuration::from_secs(600);
        let effects = match change {
            Change::Save { space, .. } => vec![Effect::MaySave {
                space: space.clone(),
                until: expires_at,
            }],
            Change::Forget { .. } => vec![Effect::ReadEnds, Effect::RemovesTurns(2)],
            Change::CreateSpace { .. } | Change::Release { .. } => Vec::new(),
        };
        Ok(ChangeReview {
            id: "change".into(),
            confirmation: "token".into(),
            effects,
            expires_at,
        })
    }

    fn apply_change(&mut self, _change: Change, _review: ChangeReview) -> Applied {
        if self.called("apply").change_unknown {
            Applied::Unknown
        } else {
            Applied::Done
        }
    }

    fn prepare(&mut self, question: Question) -> Result<Review, LocalError> {
        let mode = self.mode;
        let mut state = self.called("prepare");
        state.prepared += 1;
        let mut review = Review {
            turn: format!("turn-{}", state.prepared),
            mode,
            thread: question.thread,
            question: question.text,
            records: question.records,
            previous: question.previous,
            carried: state.carried,
            processor: question.processor,
            expires_at: Timestamp::now() + state.valid,
            transcript: Transcript::Keep,
            stores_turn: mode != LocalMode::Temporary,
            confirmation: "token".into(),
        };
        (state.spoil)(&mut review);
        Ok(review)
    }

    fn confirm(&mut self, review: Review) -> Confirmed {
        let mut state = self.called("confirm");
        match state.outcome {
            Outcome::Answered => {
                if review.stores_turn {
                    state.turns.push(Stored {
                        id: review.turn.clone(),
                        question: review.question.to_string(),
                        processor: review.processor,
                    });
                }
                Confirmed::Answered(Answer {
                    turn: review.turn,
                    text: private(ANSWER),
                    stored: review.stores_turn,
                    forgotten: state.forgotten,
                })
            }
            Outcome::Refused => Confirmed::Refused(LocalError::Refused),
            Outcome::Used => Confirmed::Used {
                answered: false,
                stored: false,
            },
            Outcome::Unknown => Confirmed::Unknown,
            Outcome::Stray => Confirmed::Answered(Answer {
                turn: "another".into(),
                text: private(ANSWER),
                stored: false,
                forgotten: 0,
            }),
            Outcome::Lost => std::panic::resume_unwind(Box::new(())),
        }
    }
}

struct Rig {
    pane: LocalPane,
    plan: Shared,
}

impl Rig {
    fn open(plan: Shared, mode: Option<LocalMode>) -> TestResult<Self> {
        let pane = LocalPane::open(Arc::new(Connector(Arc::clone(&plan))), mode);
        let mut rig = Self { pane, plan };
        rig.settle()?;
        rig.draw()?;
        Ok(rig)
    }

    /// In a new conversation of a stored mode.
    fn talking(plan: Shared, mode: LocalMode) -> TestResult<Self> {
        let mut rig = Self::open(plan, Some(mode))?;
        rig.press(KeyCode::Enter)?;
        rig.write("notes")?;
        rig.press(KeyCode::Enter)?;
        assert_eq!(rig.pane.screen.page, Page::Conversation);
        Ok(rig)
    }

    fn settle(&mut self) -> TestResult {
        for _ in 0..5000 {
            self.pane.tick();
            if self.pane.screen.wait.is_none() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(TestError::Missing("reply of the worker"))
    }

    fn key(&mut self, key: KeyEvent) -> TestResult<Step> {
        let step = self.pane.handle_event(PaneEvent::Key(key));
        self.settle()?;
        Ok(step)
    }

    fn press(&mut self, code: KeyCode) -> TestResult<Step> {
        self.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// Presses a key without waiting for the worker.
    fn tap(&mut self, code: KeyCode) {
        self.pane
            .handle_event(PaneEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn write(&mut self, text: &str) -> TestResult {
        for ch in text.chars() {
            self.press(KeyCode::Char(ch))?;
        }
        Ok(())
    }

    fn ask(&mut self, text: &str) -> TestResult {
        self.write(text)?;
        self.press(KeyCode::Enter)?;
        Ok(())
    }

    fn draw_in(&mut self, width: u16, height: u16) -> TestResult<String> {
        let mut terminal =
            Terminal::new(TestBackend::new(width, height)).map_err(ctx("test terminal"))?;
        terminal
            .draw(|frame| {
                let area = frame.area();
                self.pane.render(frame, area);
            })
            .map_err(ctx("draw"))?;
        Ok(display_buffer_text(terminal.backend().buffer()))
    }

    fn draw(&mut self) -> TestResult<String> {
        self.draw_in(130, 44)
    }

    fn count(&self, name: &str) -> usize {
        plan(&self.plan)
            .calls
            .iter()
            .filter(|call| **call == name)
            .count()
    }

    fn draft(&self) -> TestResult<&str> {
        self.pane
            .screen
            .chat
            .as_ref()
            .map(|chat| chat.draft.text())
            .ok_or(TestError::Missing("conversation"))
    }

    fn reviewing(&self) -> bool {
        matches!(self.pane.screen.overlay, Some(Overlay::Question(_)))
    }
}

fn repeated(code: KeyCode) -> KeyEvent {
    KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat)
}

fn alt(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::ALT)
}

#[test]
fn enter_only_reviews_and_one_separate_key_sends_once() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.write(QUESTION)?;
    rig.key(repeated(KeyCode::Enter))?;
    assert_eq!(rig.count("prepare"), 0);
    rig.press(KeyCode::Enter)?;
    assert!(rig.reviewing());
    // Nothing of the review was drawn yet.
    rig.press(KeyCode::Char('y'))?;
    let shown = rig.draw()?;
    for part in [
        QUESTION,
        "Memories: none",
        "Earlier question: none",
        "small",
    ] {
        assert!(shown.contains(part), "{part}");
    }
    rig.key(repeated(KeyCode::Char('y')))?;
    rig.press(KeyCode::Enter)?;
    rig.press(KeyCode::Enter)?;
    rig.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL))?;
    assert_eq!((rig.count("prepare"), rig.count("confirm")), (1, 0));
    rig.press(KeyCode::Char('y'))?;
    rig.press(KeyCode::Enter)?;
    assert_eq!((rig.count("prepare"), rig.count("confirm")), (1, 1));
    assert_eq!(rig.draft()?, "");
    let shown = rig.draw()?;
    assert_eq!(shown.matches(ANSWER).count(), 1);
    Ok(())
}

#[test]
fn a_long_review_must_be_read_to_the_end() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.ask(&"many words ".repeat(40))?;
    rig.draw_in(30, 14)?;
    rig.press(KeyCode::Char('y'))?;
    assert!(rig.reviewing());
    for _ in 0..200 {
        rig.press(KeyCode::Down)?;
    }
    rig.draw_in(30, 14)?;
    // A window that is too small shows nothing that could be confirmed.
    rig.draw_in(12, 5)?;
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.count("confirm"), 0);
    rig.draw_in(30, 14)?;
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.count("confirm"), 1);
    Ok(())
}

#[test]
fn esc_and_expiry_drop_the_review_and_keep_the_draft() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.ask(QUESTION)?;
    rig.draw()?;
    rig.press(KeyCode::Esc)?;
    assert!(!rig.reviewing());
    assert_eq!(rig.draft()?, QUESTION);
    plan(&rig.plan).valid = SignedDuration::from_millis(300);
    rig.press(KeyCode::Enter)?;
    rig.draw()?;
    std::thread::sleep(Duration::from_millis(350));
    rig.press(KeyCode::Char('y'))?;
    rig.settle()?;
    assert!(!rig.reviewing());
    assert_eq!(
        rig.pane.screen.notice,
        Some(Notice::Error(LocalError::Expired))
    );
    assert_eq!(rig.draft()?, QUESTION);
    assert_eq!(rig.count("confirm"), 0);
    Ok(())
}

#[test]
fn an_uncertain_outcome_is_shown_and_never_sent_again() -> TestResult {
    for outcome in [Outcome::Unknown, Outcome::Stray, Outcome::Lost] {
        for mode in [LocalMode::Local, LocalMode::Temporary] {
            let shared = shared();
            plan(&shared).outcome = outcome;
            let mut rig = if mode == LocalMode::Temporary {
                Rig::open(shared, Some(mode))?
            } else {
                Rig::talking(shared, mode)?
            };
            rig.ask(QUESTION)?;
            rig.draw()?;
            rig.press(KeyCode::Char('y'))?;
            for code in [KeyCode::F(5), KeyCode::Enter, KeyCode::Char('y')] {
                let shown = rig.draw()?;
                assert!(shown.contains("The outcome is unknown."));
                assert!(shown.contains(QUESTION));
                rig.press(code)?;
            }
            assert_eq!(rig.draft()?, "y");
            assert_eq!((rig.count("prepare"), rig.count("confirm")), (1, 1));
        }
    }
    Ok(())
}

#[test]
fn a_used_approval_does_not_return_the_text() -> TestResult {
    let shared = shared();
    plan(&shared).outcome = Outcome::Used;
    let mut rig = Rig::talking(shared, LocalMode::Local)?;
    rig.ask(QUESTION)?;
    rig.draw()?;
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.draft()?, "");
    assert!(rig.draw()?.contains("already used, without a confirmed"));
    Ok(())
}

#[test]
fn a_refused_question_returns_to_the_composer() -> TestResult {
    let shared = shared();
    plan(&shared).outcome = Outcome::Refused;
    let mut rig = Rig::talking(shared, LocalMode::Local)?;
    rig.ask(QUESTION)?;
    rig.draw()?;
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.draft()?, QUESTION);
    assert_eq!(
        rig.pane.screen.notice,
        Some(Notice::Error(LocalError::Refused))
    );
    let own = rig.pane.screen.chat.as_ref().map(|chat| chat.own.len());
    assert_eq!(own, Some(0));
    Ok(())
}

/// Picks the only record of the only space.
fn pick(rig: &mut Rig) -> TestResult {
    rig.press(KeyCode::F(4))?;
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    assert_eq!(rig.pane.screen.page, Page::Record);
    rig.press(KeyCode::Enter)?;
    for _ in 0..3 {
        rig.press(KeyCode::Esc)?;
    }
    assert_eq!(rig.pane.screen.page, Page::Conversation);
    Ok(())
}

#[test]
fn a_review_of_something_else_is_refused() -> TestResult {
    let spoils: [fn(&mut Review); 7] = [
        |review| review.question = private("Something else"),
        |review| {
            for record in &mut review.records {
                record.revision = record.revision.saturating_add(1);
            }
        },
        |review| review.processor = api(),
        |review| review.previous = Some("older".into()),
        |review| review.mode = LocalMode::Private,
        |review| review.thread = Some(private("other")),
        |review| review.records.clear(),
    ];
    for spoil in spoils {
        let shared = shared();
        plan(&shared).spoil = spoil;
        let mut rig = Rig::talking(shared, LocalMode::Local)?;
        pick(&mut rig)?;
        rig.ask(QUESTION)?;
        assert!(!rig.reviewing());
        assert_eq!(
            rig.pane.screen.notice,
            Some(Notice::Error(LocalError::Changed))
        );
        rig.draw()?;
        rig.press(KeyCode::Char('Y'))?;
        assert_eq!(rig.count("confirm"), 0);
        assert!(rig.draft()?.starts_with(QUESTION));
    }
    Ok(())
}

#[test]
fn a_question_goes_with_the_chosen_record_and_the_earlier_question() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.ask(QUESTION)?;
    rig.draw()?;
    rig.press(KeyCode::Char('y'))?;
    pick(&mut rig)?;
    rig.key(alt('p'))?;
    rig.ask("And in winter?")?;
    let shown = rig.draw()?;
    for part in ["/ tea, version 1", "goes along with its answer", QUESTION] {
        assert!(shown.contains(part), "{part}");
    }
    rig.press(KeyCode::Esc)?;
    // One step further there is no older question left.
    rig.key(alt('p'))?;
    rig.key(alt('1'))?;
    let chat = rig
        .pane
        .screen
        .chat
        .as_ref()
        .ok_or(TestError::Missing("conversation"))?;
    assert!(chat.previous.is_none() && chat.picks.is_empty());
    Ok(())
}

#[test]
fn a_private_conversation_offers_nothing_outside_this_program() -> TestResult {
    let shared = shared();
    plan(&shared).models = vec![api(), inside()];
    let mut rig = Rig::talking(Arc::clone(&shared), LocalMode::Private)?;
    assert!(rig.pane.screen.model == Some(inside()));
    plan(&shared).spoil = |review| review.processor = api();
    rig.ask(QUESTION)?;
    assert!(!rig.reviewing());
    plan(&shared).spoil = |_| {};
    rig.press(KeyCode::Enter)?;
    let mut shown = rig.draw()?;
    rig.press(KeyCode::Esc)?;
    for code in [KeyCode::F(3), KeyCode::F(4), KeyCode::F(9), KeyCode::F(2)] {
        rig.press(code)?;
        shown.push_str(&rig.draw()?);
    }
    for word in ["API", ENDPOINT, "large", "loopback", "Sent to", "network"] {
        assert!(!shown.contains(word), "{word}");
    }

    plan(&shared).models = vec![api()];
    let mut rig = Rig::talking(shared, LocalMode::Private)?;
    rig.ask(QUESTION)?;
    assert_eq!(rig.pane.screen.notice, Some(Notice::ChooseModel));
    assert_eq!((rig.count("prepare"), rig.count("confirm")), (2, 0));
    Ok(())
}

#[test]
fn a_model_at_an_address_is_chosen_only_by_the_owner() -> TestResult {
    let shared = shared();
    plan(&shared).models = vec![api()];
    let mut rig = Rig::talking(shared, LocalMode::Local)?;
    rig.ask(QUESTION)?;
    assert_eq!(rig.pane.screen.notice, Some(Notice::ChooseModel));
    rig.press(KeyCode::F(3))?;
    assert!(rig.draw()?.contains("Text leaves this device"));
    rig.press(KeyCode::Enter)?;
    assert_eq!(rig.pane.screen.page, Page::Conversation);
    rig.press(KeyCode::Enter)?;
    let shown = rig.draw()?;
    assert_eq!(shown.matches(ENDPOINT).count(), 2);
    assert!(shown.contains("The provider may keep it."));
    Ok(())
}

#[test]
fn commands_and_pasted_lines_are_plain_text() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.write("/exec")?;
    rig.pane
        .handle_event(PaneEvent::Paste("\r\n/clear\r\nend".into()));
    rig.settle()?;
    assert_eq!(rig.draft()?, "/exec\n/clear\nend");
    rig.pane.handle_event(PaneEvent::Paste("\u{1b}[2J".into()));
    assert_eq!(rig.draft()?, "/exec\n/clear\nend");
    assert_eq!((rig.count("prepare"), rig.count("confirm")), (0, 0));
    Ok(())
}

#[test]
fn the_header_names_mode_destination_and_last_check_everywhere() -> TestResult {
    let at = Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_750_000_000);
    let shared = shared();
    plan(&shared).definition = Definition::LastVerified(at);
    let mut rig = Rig::talking(shared, LocalMode::Local)?;
    let verified = format!("last verified {}", text::date(at));
    let header = |shown: &str| -> bool {
        let lines = shown.lines().take(3).collect::<Vec<_>>();
        lines.len() == 3
            && lines[0].contains("Local · Local conversations")
            && lines[1].contains("Inside this program · local-gguf / small")
            && lines[2].contains("Device workshop · Assistant Mara")
            && lines[2].contains(&verified)
    };
    for code in [
        KeyCode::F(2),
        KeyCode::F(3),
        KeyCode::F(4),
        KeyCode::F(9),
        KeyCode::Esc,
    ] {
        rig.press(code)?;
        assert!(header(&rig.draw()?), "{code:?}");
    }
    rig.ask(QUESTION)?;
    assert!(rig.reviewing());
    assert!(header(&rig.draw()?));
    Ok(())
}

#[test]
fn a_device_without_an_assistant_gets_a_clear_message() -> TestResult {
    let shared = shared();
    plan(&shared).open = Some(LocalError::NoAssistant);
    let mut rig = Rig::open(Arc::clone(&shared), Some(LocalMode::Local))?;
    let shown = rig.draw()?;
    for part in ["does not know an assistant", "F5 Reload", "Esc Close"] {
        assert!(shown.contains(part), "{part}");
    }
    plan(&shared).open = None;
    rig.press(KeyCode::F(5))?;
    assert_eq!(rig.pane.screen.page, Page::Threads);
    Ok(())
}

#[test]
fn a_temporary_conversation_never_touches_the_store() -> TestResult {
    let shared = shared();
    {
        let mut state = plan(&shared);
        state.carried = 2;
        state.forgotten = 3;
    }
    let mut rig = Rig::open(shared, Some(LocalMode::Temporary))?;
    for code in [KeyCode::F(2), KeyCode::F(4), KeyCode::F(6)] {
        rig.press(code)?;
        assert_eq!(rig.pane.screen.page, Page::Conversation);
    }
    rig.key(alt('p'))?;
    rig.ask(QUESTION)?;
    let shown = rig.draw()?;
    assert!(shown.contains("go along: 2"));
    assert!(shown.contains("Questions and answers are not saved."));
    rig.press(KeyCode::Char('y'))?;
    let shown = rig.draw()?;
    for part in [ANSWER, "were dropped: 3", "This answer is not saved."] {
        assert!(shown.contains(part), "{part}");
    }
    for name in ["threads", "history", "turn", "spaces", "records", "record"] {
        assert_eq!(rig.count(name), 0, "{name}");
    }
    Ok(())
}

#[test]
fn memory_changes_only_after_a_review_with_all_effects() -> TestResult {
    let mut rig = Rig::open(shared(), Some(LocalMode::Local))?;
    rig.press(KeyCode::F(4))?;
    let shown = rig.draw()?;
    assert!(shown.contains("Number of memories unknown"));
    assert!(!shown.contains("Memories: 0") && !shown.contains('\u{202e}'));
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;

    // A new memory: name, text, review, separate key.
    rig.press(KeyCode::Enter)?;
    rig.ask("tea")?;
    assert_eq!(rig.pane.screen.notice, Some(Notice::Taken));
    rig.ask("-time")?;
    rig.ask("Likes it hot")?;
    let shown = rig.draw()?;
    for part in ["tea-time", "Likes it hot", "This device may save"] {
        assert!(shown.contains(part), "{part}");
    }
    rig.press(KeyCode::Enter)?;
    assert_eq!(rig.count("apply"), 0);
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.count("apply"), 1);
    assert_eq!(rig.pane.screen.notice, Some(Notice::Done));
    assert_eq!(rig.pane.screen.page, Page::Records);

    // Forgetting with an uncertain outcome is not repeated.
    plan(&rig.plan).change_unknown = true;
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    let shown = rig.draw()?;
    assert!(shown.contains("Green") && !shown.contains(['\u{1b}', '\u{7}']));
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    let shown = rig.draw()?;
    for part in ["Forget version 1", "permission to read", "are removed: 2"] {
        assert!(shown.contains(part), "{part}");
    }
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.pane.screen.notice, Some(Notice::ChangeUnknown));
    rig.press(KeyCode::Char('y'))?;
    rig.press(KeyCode::F(5))?;
    assert_eq!(rig.count("apply"), 2);
    Ok(())
}

#[test]
fn giving_up_a_reopened_store_keeps_the_page_and_the_question() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.write(QUESTION)?;
    rig.tap(KeyCode::Enter);
    rig.tap(KeyCode::Esc);
    rig.tap(KeyCode::Enter);
    assert_eq!(rig.pane.screen.wait, Some(Wait::Opening));
    rig.tap(KeyCode::Esc);
    assert_eq!(rig.pane.screen.wait, None);
    assert_eq!(rig.pane.screen.page, Page::Conversation);
    assert_eq!(rig.draft()?, QUESTION);

    // Esc cancels the review also while the page behind it still loads.
    rig.press(KeyCode::Enter)?;
    assert!(rig.reviewing());
    rig.pane.screen.wait = Some(Wait::Loading);
    rig.tap(KeyCode::Esc);
    assert!(!rig.reviewing());
    assert_eq!(rig.pane.screen.page, Page::Conversation);
    assert_eq!(rig.draft()?, QUESTION);
    assert_eq!(rig.count("confirm"), 0);
    Ok(())
}

#[test]
fn giving_up_a_reopened_store_keeps_the_editor_and_its_space() -> TestResult {
    let mut rig = Rig::open(shared(), Some(LocalMode::Local))?;
    rig.press(KeyCode::F(4))?;
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    rig.press(KeyCode::Enter)?;
    rig.ask("tea-time")?;
    rig.write("Likes it hot")?;
    rig.tap(KeyCode::Enter);
    rig.tap(KeyCode::Esc);
    rig.tap(KeyCode::Enter);
    assert_eq!(rig.pane.screen.wait, Some(Wait::Opening));
    rig.tap(KeyCode::Esc);
    assert_eq!(rig.pane.screen.page, Page::Records);
    assert!(rig.pane.screen.space.is_some() && rig.pane.screen.editor.is_some());

    // A store that does not open closes the space but not the editor. The
    // saved memory then leads to the list of spaces, not to an empty page.
    plan(&rig.plan).open = Some(LocalError::Unavailable);
    rig.press(KeyCode::Enter)?;
    assert!(rig.pane.screen.space.is_none() && rig.pane.screen.editor.is_some());
    plan(&rig.plan).open = None;
    rig.press(KeyCode::Enter)?;
    rig.draw()?;
    rig.press(KeyCode::Char('y'))?;
    assert_eq!(rig.count("apply"), 1);
    assert_eq!(rig.pane.screen.page, Page::Spaces);
    assert_eq!(rig.pane.screen.notice, Some(Notice::Done));
    assert!(rig.draw()?.contains("Number of memories unknown"));
    Ok(())
}

#[test]
fn leaving_asks_for_an_unsent_text_and_closes_the_worker() -> TestResult {
    let mut rig = Rig::talking(shared(), LocalMode::Local)?;
    rig.write("draft")?;
    rig.press(KeyCode::Esc)?;
    assert_eq!(rig.pane.screen.page, Page::Threads);
    assert_eq!(rig.press(KeyCode::Esc)?, Step::Redraw);
    assert!(rig.draw()?.contains("Discard the unsent text?"));
    rig.press(KeyCode::Esc)?;
    assert_eq!(rig.draft()?, "draft");
    rig.press(KeyCode::Esc)?;
    assert_eq!(rig.press(KeyCode::Char('y'))?, Step::Leave);
    assert!(rig.pane.screen.chat.is_none());

    let rig = Rig::open(shared(), Some(LocalMode::Private))?;
    let shared = Arc::clone(&rig.plan);
    drop(rig);
    for _ in 0..5000 {
        if plan(&shared).calls.contains(&"closed") {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err(TestError::Missing("closed worker"))
}

#[test]
fn the_choice_of_the_mode_comes_first_and_returns() -> TestResult {
    let mut rig = Rig::open(shared(), None)?;
    let shown = rig.draw()?;
    for part in ["Private", "Temporary", "Nothing leaves this device."] {
        assert!(shown.contains(part), "{part}");
    }
    assert_eq!(rig.count("open"), 0);
    rig.press(KeyCode::Down)?;
    rig.press(KeyCode::Enter)?;
    assert_eq!(rig.pane.screen.mode, Some(LocalMode::Private));
    assert_eq!(rig.press(KeyCode::Esc)?, Step::Redraw);
    assert_eq!(rig.pane.screen.page, Page::Modes);
    assert_eq!(rig.press(KeyCode::Esc)?, Step::Leave);
    Ok(())
}

#[test]
fn the_composer_edits_whole_characters_and_keeps_its_limit() {
    let mut composer = Composer::new(8, true);
    assert!(composer.insert("ab\r\na\u{301}"));
    assert_eq!(composer.text(), "ab\na\u{301}");
    composer.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(composer.text(), "ab\n");
    let long = "x".repeat(6);
    assert!(!composer.insert(&long) && !composer.set("123456789"));
    assert_eq!(composer.text(), "ab\n");
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(composer.key(enter), Edit::Ignored);
    assert_eq!(composer.take().as_str(), "ab\n");
    assert!(composer.is_empty());

    let mut name = Composer::new(8, false);
    assert!(!name.insert("a\nb") && name.is_empty());
}

/// A key missing from the catalogs would silently stay English.
#[test]
fn names_are_translated() {
    let names = |language| {
        with_language(language, || {
            [
                title(language),
                entry(language),
                text::mode_name(LocalMode::Local),
                text::mode_name(LocalMode::Private),
                text::mode_name(LocalMode::Temporary),
            ]
        })
    };
    let english = names(UiLanguage::English);
    for (first, second) in english.iter().zip(names(UiLanguage::Japanese)) {
        assert_ne!(*first, second);
    }
}
