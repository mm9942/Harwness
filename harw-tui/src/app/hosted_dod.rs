//! Human-operated security pane for the current pinned hosted visit.

mod assignments;
mod audit;
mod counts;
mod detail;
mod observations;
pub use assignments::detail_lines;

use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use harwness_sdk::{
    DodAnswerIntent, DodChoice, DodPageCursor, DodQuestion, DodReceipt, DodRecovery, DodSnapshot,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::hosted::{HostedConnector, HostedDodConnector, HostedDodSource};
use crate::sanitize::sanitize_inline as clean;

const REVIEW_QUESTION: &str = "Enter Review and choose answer";
const INSPECT_QUESTION: &str = "Enter Inspect metadata";
const LOOK_UP_RECEIPT: &str = "Enter Look up this saved request";

pub(crate) async fn run(connector: Arc<dyn HostedDodConnector>) -> Result<(), super::TuiError> {
    use crossterm::event::{Event, KeyModifiers, poll, read};
    use std::{io, time::Duration};

    let mut terminal = super::terminal::TerminalGuard::enter()?;
    let mut view = HostedDod::open_pinned(connector);
    let mut redraw = true;
    loop {
        if redraw {
            terminal.terminal().draw(|frame| view.render(frame))?;
            view.did_draw();
        }
        let input = tokio::task::spawn_blocking(|| -> io::Result<_> {
            if !poll(Duration::from_millis(100))? {
                return Ok(None);
            }
            Ok(Some((read()?, Instant::now())))
        })
        .await
        .map_err(io::Error::other)??;
        redraw = view.poll();
        match input {
            Some((Event::Key(key), _))
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'd')) =>
            {
                return Ok(());
            }
            Some((Event::Key(key), captured)) => {
                if view.key(key, Some(captured)) {
                    return Ok(());
                }
                redraw = true;
            }
            Some((Event::Resize(_, _), _)) => {
                view.invalidate_draw();
                redraw = true;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Findings,
    Inbox,
    Decisions,
    Receipts,
    Sensors,
    DefenseAudit,
    Assignments,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Self::Findings => Self::Inbox,
            Self::Inbox => Self::Decisions,
            Self::Decisions => Self::Receipts,
            Self::Receipts => Self::Sensors,
            Self::Sensors => Self::DefenseAudit,
            Self::DefenseAudit => Self::Assignments,
            Self::Assignments => Self::Findings,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Findings => "Findings",
            Self::Inbox => "Inbox",
            Self::Decisions => "Decisions",
            Self::Receipts => "Receipts",
            Self::Sensors => "Sensors",
            Self::DefenseAudit => "Defense audit",
            Self::Assignments => "Assistant assignments",
        }
    }
}

struct Pending {
    updates: oneshot::Receiver<Update>,
    task: JoinHandle<()>,
}

impl Pending {
    fn start(work: impl Future<Output = Update> + Send + 'static) -> Self {
        let (send, updates) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = send.send(work.await);
        });
        Self { updates, task }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Read = Result<DodSnapshot, String>;
type Saved = Result<Vec<DodRecovery>, String>;

enum Update {
    Open(Result<Arc<dyn HostedDodSource>, String>),
    Refresh(Read, Saved),
    Sent(Result<DodReceipt, String>, Saved),
    LookedUp(Result<Option<DodReceipt>, String>, Saved),
}

struct Draft {
    question: DodQuestion,
    answer: Option<DodAnswerIntent>,
    review: ReviewScroll,
}

#[derive(Clone, Copy)]
struct ReviewPage {
    top: u16,
    width: u16,
    height: u16,
    lines: usize,
}

impl ReviewPage {
    fn last_top(self) -> u16 {
        u16::try_from(self.lines.saturating_sub(usize::from(self.height))).unwrap_or(u16::MAX)
    }
}

#[derive(Default)]
struct ReviewScroll {
    top: u16,
    reviewed_until: usize,
    page: Option<ReviewPage>,
    geometry: Option<(u16, u16)>,
    drawn: Option<Instant>,
}

#[derive(Default)]
struct RowActionDraw {
    painted: Cell<bool>,
    at: Option<Instant>,
}

impl RowActionDraw {
    fn invalidate(&mut self) {
        self.painted.set(false);
        self.at = None;
    }

    fn did_draw(&mut self) {
        if self.painted.replace(false) {
            self.at.get_or_insert_with(Instant::now);
        } else {
            self.at = None;
        }
    }
}

impl ReviewScroll {
    fn did_draw(&mut self, page: Option<ReviewPage>, has_answer: bool) {
        self.page = page;
        let Some(page) = page else {
            self.drawn = None;
            return;
        };
        let geometry = Some((page.width, page.height));
        if self.geometry != geometry {
            self.reviewed_until = 0;
            self.drawn = None;
            self.geometry = geometry;
        }
        self.top = page.top;
        let first = usize::from(page.top);
        if has_answer && first <= self.reviewed_until {
            let end = (first + usize::from(page.height)).min(page.lines);
            self.reviewed_until = self.reviewed_until.max(end);
        }
        if has_answer && self.reviewed_until >= page.lines {
            self.drawn.get_or_insert_with(Instant::now);
        } else {
            self.drawn = None;
        }
    }

    fn scroll(&mut self, key: KeyCode) {
        let Some(page) = self.page else { return };
        let next = match key {
            KeyCode::Up => page.top.saturating_sub(1),
            KeyCode::Down => page.top.saturating_add(1),
            KeyCode::PageUp => page.top.saturating_sub(page.height),
            KeyCode::PageDown => page.top.saturating_add(page.height),
            _ => return,
        }
        .min(page.last_top());
        if next != self.top {
            self.top = next;
            self.page = None;
            self.drawn = None;
        }
    }
}

pub(super) struct HostedDod {
    label: String,
    connector: Arc<dyn HostedDodConnector>,
    source: Option<Arc<dyn HostedDodSource>>,
    pending: Option<Pending>,
    snapshot: Option<DodSnapshot>,
    freshness: Option<observations::Freshness>,
    evidence_scroll: Cell<observations::EvidenceScroll>,
    guide: assignments::Guide,
    saved: Option<Vec<DodRecovery>>,
    last_receipt: Option<DodReceipt>,
    tab: Tab,
    selected: usize,
    draft: Option<Draft>,
    painted: Cell<Option<ReviewPage>>,
    row_action: RowActionDraw,
    notice: String,
}

impl std::fmt::Debug for HostedDod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedDod").finish_non_exhaustive()
    }
}

struct HostedVisit(Arc<dyn HostedConnector>);

impl HostedDodConnector for HostedVisit {
    fn alias(&self) -> &str {
        self.0.alias()
    }

    fn node(&self) -> &str {
        self.0.node()
    }

    fn dod(self: Arc<Self>) -> crate::hosted::DodFuture<'static, Arc<dyn HostedDodSource>> {
        self.0.clone().dod()
    }
}

impl HostedDod {
    pub(super) fn open(connector: Arc<dyn HostedConnector>) -> Self {
        Self::open_pinned(Arc::new(HostedVisit(connector)))
    }

    fn open_pinned(connector: Arc<dyn HostedDodConnector>) -> Self {
        let label = format!("{} · {}", clean(connector.alias()), clean(connector.node()));
        let mut view = Self {
            label,
            connector,
            source: None,
            pending: None,
            snapshot: None,
            freshness: None,
            evidence_scroll: Cell::default(),
            guide: assignments::Guide::default(),
            saved: None,
            last_receipt: None,
            tab: Tab::Findings,
            selected: 0,
            draft: None,
            painted: Cell::new(None),
            row_action: RowActionDraw::default(),
            notice: String::new(),
        };
        view.refresh();
        view
    }

    pub(super) fn poll(&mut self) -> bool {
        let changed = self.expire_observations();
        let changed = self.expire_assignments() || changed;
        let Some(pending) = self.pending.as_mut() else {
            return changed;
        };
        let update = match pending.updates.try_recv() {
            Ok(update) => update,
            Err(oneshot::error::TryRecvError::Empty) => return changed,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                self.guide.cancel_navigation();
                self.notice = "The DoD request ended. Refresh or look up a saved receipt.".into();
                return true;
            }
        };
        self.pending = None;
        self.notice.clear();
        match update {
            Update::Open(Ok(source)) => {
                self.source = Some(source);
                self.refresh();
            }
            Update::Open(Err(error)) => self.notice = error,
            Update::Refresh(read, saved) => {
                self.apply_read(read);
                self.finish_assignment_read();
                self.apply_saved(saved);
            }
            Update::Sent(result, saved) => {
                self.snapshot = None;
                self.guide.begin_read(None);
                self.apply_saved(saved);
                match result {
                    Ok(receipt) => {
                        self.last_receipt = Some(receipt);
                        self.add_notice("Worker recorded the triage answer.");
                    }
                    Err(error) => self.add_notice(&error),
                }
                self.tab = Tab::Receipts;
                self.selected = 0;
            }
            Update::LookedUp(result, saved) => {
                self.apply_saved(saved);
                match result {
                    Ok(Some(receipt)) => {
                        self.last_receipt = Some(receipt);
                        self.add_notice("Exact recorded answer found on the original worker.");
                    }
                    Ok(None) => self.add_notice(
                        "No exact receipt in the bounded reply. Outcome remains unknown.",
                    ),
                    Err(error) => self.add_notice(&error),
                }
            }
        }
        true
    }

    fn add_notice(&mut self, line: &str) {
        if !self.notice.is_empty() {
            self.notice.push_str(" · ");
        }
        self.notice.push_str(line);
    }

    fn apply_read(&mut self, result: Read) {
        self.row_action.invalidate();
        self.evidence_scroll.take();
        self.snapshot = match result {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                self.add_notice(&error);
                None
            }
        };
        self.selected = 0;
        self.expire_observations();
    }

    fn apply_saved(&mut self, saved: Saved) {
        self.row_action.invalidate();
        match saved {
            Ok(saved) => {
                if self.tab == Tab::Receipts {
                    self.selected = self.selected.min(saved.len().saturating_sub(1));
                }
                self.saved = Some(saved);
            }
            Err(error) => {
                self.saved = None;
                self.add_notice(&format!("Saved receipts unavailable. {error}"));
            }
        }
    }

    fn refresh(&mut self) {
        self.read(None);
    }

    fn read(&mut self, after: Option<DodPageCursor>) {
        if self.pending.is_some() {
            return;
        }
        self.guide.begin_read(after.clone());
        self.row_action.invalidate();
        self.snapshot = None;
        if let Some(source) = self.source.clone() {
            self.notice = "Refreshing the pinned DoD source…".into();
            self.pending = Some(Pending::start(async move {
                let (read, saved) = tokio::join!(source.read(after), source.saved());
                Update::Refresh(read, saved)
            }));
        } else {
            self.notice = "Connecting to the pinned DoD source…".into();
            let connector = self.connector.clone();
            self.pending = Some(Pending::start(async move {
                Update::Open(connector.dod().await)
            }));
        }
    }

    fn answer(&mut self, intent: DodAnswerIntent) {
        if let Some(source) = self.source.clone() {
            self.notice = format!(
                "Submitting saved request {}…",
                intent.recovery().request_id()
            );
            self.pending = Some(Pending::start(async move {
                let result = source.answer(intent).await;
                let saved = source.saved().await;
                Update::Sent(result, saved)
            }));
        }
    }

    fn lookup(&mut self) {
        let Some(row) = self
            .saved
            .as_ref()
            .and_then(|saved| saved.get(self.selected))
        else {
            return;
        };
        let Some(source) = self.source.clone() else {
            return;
        };
        let id = row.request_id().to_owned();
        self.notice = format!("Looking up original receipt {id}…");
        self.pending = Some(Pending::start(async move {
            let result = source.lookup(id).await;
            let saved = source.saved().await;
            Update::LookedUp(result, saved)
        }));
    }

    /// Returns true on Escape when the pane should close.
    pub(super) fn key(&mut self, key: KeyEvent, captured: Option<Instant>) -> bool {
        self.expire_observations();
        self.expire_assignments();
        if self.draft.is_some() {
            self.draft_key(key, captured);
            return false;
        }
        if key.code == KeyCode::Esc {
            return true;
        }
        if key.code == KeyCode::Tab {
            self.guide.cancel_navigation();
            self.guide.clear_draw();
            self.tab = self.tab.next();
            self.selected = 0;
            self.evidence_scroll.take();
            self.row_action.invalidate();
            return false;
        }
        if self.pending.is_some() {
            return false;
        }
        match key.code {
            KeyCode::PageUp | KeyCode::PageDown
                if self.tab.scrollable() && key.kind != KeyEventKind::Release =>
            {
                self.evidence_scroll.get_mut().turn(key.code);
            }
            KeyCode::Up | KeyCode::Down => {
                let selected = if key.code == KeyCode::Up {
                    self.selected.saturating_sub(1)
                } else {
                    (self.selected + 1).min(self.rows().saturating_sub(1))
                };
                if self.selected != selected {
                    self.selected = selected;
                    self.evidence_scroll.take();
                    self.row_action.invalidate();
                }
            }
            KeyCode::Char('r') if key.kind == KeyEventKind::Press => self.refresh(),
            KeyCode::Char('a') if key.kind == KeyEventKind::Press && key.modifiers.is_empty() => {
                self.tab = Tab::Assignments;
                self.selected = 0;
                self.evidence_scroll.take();
                self.guide.clear_draw();
                self.row_action.invalidate();
            }
            KeyCode::Char('n') if key.kind == KeyEventKind::Press && self.tab == Tab::Inbox => {
                let next = self
                    .snapshot
                    .as_ref()
                    .and_then(|view| view.inbox.as_ref())
                    .and_then(|inbox| inbox.next.clone());
                if let Some(next) = next {
                    self.row_action.invalidate();
                    self.read(Some(next));
                }
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => match self.tab {
                Tab::Assignments if confirm_key(key, self.row_action.at, captured) => {
                    self.locate_assigned_question();
                }
                Tab::Inbox if confirm_key(key, self.row_action.at, captured) => {
                    let question = self
                        .snapshot
                        .as_ref()
                        .and_then(|view| view.inbox.as_ref())
                        .and_then(|inbox| inbox.questions.get(self.selected))
                        .cloned();
                    if let Some(question) = question {
                        self.row_action.invalidate();
                        self.draft = Some(Draft {
                            question,
                            answer: None,
                            review: ReviewScroll::default(),
                        });
                        self.painted.set(None);
                    }
                }
                Tab::Receipts if confirm_key(key, self.row_action.at, captured) => self.lookup(),
                _ => {}
            },
            _ => {}
        }
        false
    }

    fn draft_key(&mut self, key: KeyEvent, captured: Option<Instant>) {
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return;
        }
        if matches!(key.code, KeyCode::Char('1' | '2' | '3') | KeyCode::Enter) && !self.may_answer()
        {
            self.notice = "No current answer authority. Refresh the original inbox.".into();
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let choice = match key.code {
            KeyCode::Esc => {
                self.draft = None;
                return;
            }
            KeyCode::Enter if confirm_key(key, draft.review.drawn, captured) => {
                let intent = draft.answer.take();
                self.draft = None;
                if let Some(intent) = intent {
                    self.answer(intent);
                }
                return;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                draft.review.scroll(key.code);
                return;
            }
            KeyCode::Char('1') => DodChoice::AllowCurrent,
            KeyCode::Char('2') => DodChoice::TreatAsLow,
            KeyCode::Char('3') => DodChoice::TreatNormally,
            _ => return,
        };
        draft.answer = match self
            .source
            .as_ref()
            .map(|source| source.prepare(&draft.question, choice))
        {
            Some(Ok(answer)) => {
                self.notice.clear();
                Some(answer)
            }
            Some(Err(error)) => {
                self.notice = error;
                None
            }
            None => None,
        };
        draft.review = ReviewScroll::default();
        self.painted.set(None);
    }

    pub(super) fn invalidate_draw(&mut self) {
        self.evidence_scroll.take();
        self.guide.clear_draw();
        self.painted.set(None);
        self.row_action.invalidate();
        if let Some(draft) = self.draft.as_mut() {
            draft.review = ReviewScroll::default();
        }
    }

    pub(super) fn did_draw(&mut self) {
        if self.guide.did_draw() {
            self.row_action.at = None;
        }
        self.row_action.did_draw();
        if let Some(draft) = self.draft.as_mut() {
            draft
                .review
                .did_draw(self.painted.take(), draft.answer.is_some());
        }
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::Assignments => self
                .snapshot
                .as_ref()
                .map_or(0, |view| view.current_assignments().count()),
            Tab::Findings => self.snapshot.as_ref().map_or(0, |view| view.findings.len()),
            Tab::Inbox => self
                .snapshot
                .as_ref()
                .and_then(|view| view.inbox.as_ref())
                .map_or(0, |inbox| inbox.questions.len()),
            Tab::Decisions => self.snapshot.as_ref().map_or(0, |view| {
                view.verdicts.len() + view.inbox.as_ref().map_or(0, |inbox| inbox.answered.len())
            }),
            Tab::Receipts => self.saved.as_ref().map_or(0, Vec::len),
            Tab::Sensors => self.snapshot.as_ref().map_or(0, |view| view.sensors.len()),
            Tab::DefenseAudit => self
                .snapshot
                .as_ref()
                .map_or(0, |view| audit::History::from_snapshot(view).row_count()),
        }
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let outer = Block::default().borders(Borders::ALL).title(format!(
            "DoD · {} · {}",
            self.label,
            self.tab.label()
        ));
        let inner = outer.inner(area);
        frame.render_widget(outer, area);
        self.guide.start_draw();
        self.painted.set(None);
        self.row_action.painted.set(false);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(draft) = self.draft.as_ref() {
            let text = self.confirmation(draft);
            let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
            let height = inner.height.saturating_sub(1);
            if height == 0 {
                frame.render_widget(
                    Paragraph::new("Enlarge the viewport to review the answer."),
                    inner,
                );
                return;
            }
            let mut page = ReviewPage {
                top: 0,
                width: inner.width,
                height,
                lines: paragraph.line_count(inner.width),
            };
            if draft.review.geometry == Some((page.width, page.height)) {
                page.top = draft.review.top.min(page.last_top());
            }
            let body = Rect::new(inner.x, inner.y, inner.width, height);
            frame.render_widget(paragraph.scroll((page.top, 0)), body);
            let footer = Rect::new(inner.x, body.bottom(), inner.width, 1);
            frame.render_widget(Paragraph::new("↑/↓ PgUp/PgDn Scroll · Esc Back"), footer);
            self.painted.set(Some(page));
            return;
        }
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(2),
        );
        let text = self.body();
        let row_actions: &[&str] = match self.tab {
            Tab::Assignments => &[assignments::LOCATE],
            Tab::Inbox => &[REVIEW_QUESTION, INSPECT_QUESTION],
            Tab::Receipts => &[LOOK_UP_RECEIPT],
            _ => &[],
        };
        self.row_action
            .painted
            .set(self.pending.is_none() && action_line_is_visible(&text, body, row_actions));
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let (offset, keys) = if self.tab.scrollable() && body.height > 0 {
            let mut scroll = self.evidence_scroll.get();
            let lines = paragraph.line_count(body.width);
            let offset = scroll.draw(body.width, body.height, lines);
            self.evidence_scroll.set(scroll);
            (
                offset,
                if lines > usize::from(body.height) {
                    " · PgUp/PgDn Scroll"
                } else {
                    ""
                },
            )
        } else {
            (0, "")
        };
        if offset > 0 {
            // The action line can be out of view.
            self.row_action.painted.set(false);
        }
        frame.render_widget(paragraph.scroll((offset, 0)), body);
        let footer = Rect::new(inner.x, body.bottom(), inner.width, inner.height.min(2));
        frame.render_widget(
            Paragraph::new(format!(
                "{}\nTab · ↑/↓ Select{keys} · r Refresh · Esc Back",
                clean(&self.notice)
            )),
            footer,
        );
    }

    fn confirmation(&self, draft: &Draft) -> String {
        let question = &draft.question;
        let mut lines = vec![
            format!("Worker {}", self.label),
            format!("Finding {}", clean(question.finding_id())),
            format!("Record {}", clean(question.record_digest())),
            format!(
                "Dispatcher {} · occurrence {}",
                clean(question.owner_epoch()),
                question.revision()
            ),
            format!(
                "{} · sensor {} · asked {} · expires {}",
                clean(question.severity()),
                clean(question.sensor()),
                question.asked_unix(),
                question.expires_unix()
            ),
        ];
        if let Some(finding) = self.snapshot.as_ref().and_then(|view| {
            view.findings.iter().find(|row| {
                row.id == question.finding_id()
                    && row.record_digest.as_deref() == Some(question.record_digest())
            })
        }) {
            lines.push(clean(&finding.summary));
        }
        if let Some(answer) = draft.answer.as_ref() {
            let saved = answer.recovery();
            lines.push(format!("Recipient {}", clean(saved.recipient())));
            lines.push(format!("Request {}", clean(saved.request_id())));
            lines.push(format!("Selected {}", choice(saved.choice())));
            lines.push("Enter Confirm this exact triage answer · Esc Cancel".into());
        } else if self.may_answer() {
            lines.push(
                "1 Allow current (skip triage) · 2 Treat as low (skip triage) · 3 Route normally"
                    .into(),
            );
            lines.push("Choose an option to review the exact answer. Esc Back".into());
        } else {
            lines.push("Answering is unavailable for this source or question. Esc Back".into());
        }
        if !self.notice.is_empty() {
            lines.push(clean(&self.notice));
        }
        lines.join("\n")
    }

    fn body(&self) -> String {
        if self.tab == Tab::Receipts {
            return self.receipts_body();
        }
        let Some(view) = self.snapshot.as_ref() else {
            if self.pending.is_some() {
                return "Waiting for a fresh DoD view…".into();
            }
            return "No current DoD view. Press r to refresh.".into();
        };
        match self.tab {
            Tab::Assignments => self.guide.body(view, self.selected),
            Tab::Findings => self.findings_body(view),
            Tab::Inbox => self.inbox_body(view),
            Tab::Decisions => self.decisions_body(view),
            Tab::Receipts => String::new(),
            Tab::Sensors => self.sensors_body(view),
            Tab::DefenseAudit => audit::History::from_snapshot(view).body(self.selected),
        }
    }

    fn findings_body(&self, view: &DodSnapshot) -> String {
        let freshness = health_freshness(view);
        let source = if view.verified_source {
            "verified system export"
        } else {
            "unverified source"
        };
        let mut lines = vec![format!(
            "{source} · health {} / {freshness} · snapshot {}",
            clean(&view.health),
            view.as_of_unix
        )];
        if let Some(written) = view.health_written_unix {
            lines.push(format!("Health publication {written}"));
        }
        lines.push(health_schema(view));
        let assigned = view.current_assignments().count();
        if assigned > 0 {
            lines.push(format!(
                "Assistant assignments on this page · {assigned} · a View guidance"
            ));
        }
        if !view.installed {
            lines.push("DoD producer is not installed.".into());
        }
        lines.push(format!(
            "Warden activation at snapshot · {} · effects checked separately",
            clean(&view.warden_activation)
        ));
        if view.current_health_stale() != Some(false) {
            lines.push("Current sensor coverage unknown. Refresh the source.".into());
        } else if let Some(coverage) = &view.coverage {
            lines.push(format!(
                "Coverage · filesystem {} · advisory {} · Docker {} · IPC {} · Landlock {}",
                clean(&coverage.filesystem),
                clean(&coverage.advisory_db),
                clean(&coverage.docker_cgroupfs),
                clean(&coverage.ipc_listener),
                clean(&coverage.landlock)
            ));
        } else {
            lines.push("Producer coverage unknown.".into());
        }
        if let Some(status) = &view.owner_status {
            lines.push(format!("Dispatcher at snapshot · {}", clean(status)));
        }
        if let Some(probes) = &view.probes {
            lines.push(format!(
                "IPC probes at snapshot · connected {} · events {} · drops {} · rejected {} · decode errors {}",
                count(probes.connected),
                count(probes.events),
                count(probes.dropped),
                count(probes.rejected),
                count(probes.decode_errors),
            ));
        }
        lines.push(format!(
            "Findings {} · {}",
            clean(&view.findings_state),
            if view.findings_complete {
                "complete view"
            } else {
                "bounded or incomplete view"
            }
        ));
        lines.push(format!(
            "{} shown · {} retained at snapshot",
            view.findings.len(),
            count(view.findings_retained_total)
        ));
        // The export can cover more findings than the visible page.
        lines.push(counts::retained(
            view.verified_source,
            view.findings_retained_severity.as_ref().map(|counts| {
                [
                    counts.critical,
                    counts.high,
                    counts.medium,
                    counts.low,
                    counts.info,
                    counts.other,
                ]
            }),
        ));
        lines.push(counts::incidents(
            view.current_inbox(),
            view.inbox.as_ref().and_then(|inbox| inbox.open_incidents),
        ));
        lines.push(audit::History::from_snapshot(view).summary());
        if view.verified_empty {
            lines.push("The worker verified an empty findings export.".into());
        }
        if let Some(finding) = view.findings.get(self.selected) {
            lines.push(String::new());
            lines.push(format!(
                "Finding {} of {} · {} · {} · observed {}",
                self.selected + 1,
                view.findings.len(),
                clean(&finding.severity),
                clean(&finding.rule),
                finding.observed_unix
            ));
            lines.push(format!(
                "{} · {}",
                clean(&finding.id),
                finding
                    .basis
                    .as_deref()
                    .map_or_else(|| "observation basis unknown".into(), clean)
            ));
            lines.push(clean(&finding.summary));
            if let Some(digest) = &finding.record_digest {
                lines.push(format!("Record {}", clean(digest)));
            }
            if finding.scope_obfuscated {
                lines.push("Producer obfuscated the originating scope.".into());
            }
            lines.extend(detail::attribution(finding.attribution.as_ref()));
            if let Some(sample) = view.current_containment(self.selected) {
                let bit = |value| match value {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "unknown",
                };
                lines.push(format!(
                    "Target {} · observed {} · freeze requested {} · kernel frozen {} · Warden marker {}",
                    clean(&sample.target_digest), sample.observed_unix,
                    bit(sample.freeze_requested), bit(sample.kernel_frozen), bit(sample.warden_marker_present)
                ));
                lines.push(
                    match sample.network_generation.zip(sample.network_observed_unix) {
                        Some((generation, time)) => format!(
                            "Rules at {time} · generation {generation} · ingress {} · egress {}",
                            bit(sample.network_ingress),
                            bit(sample.network_egress)
                        ),
                        None => "Network rules unknown · no fresh target-bound readback".into(),
                    },
                );
                if let Some((checked, deadline)) = sample
                    .warden_hold_checked_unix
                    .zip(sample.warden_thaw_at_unix)
                {
                    lines.push(format!("Warden timer checked {checked} · planned thaw {deadline} · verify actual release separately"));
                } else {
                    lines.push("Warden timer and release status unknown.".into());
                }
                lines.push("Filesystem, IPC, devices and inherited handles unknown.".into());
            } else {
                lines.push("Live containment unknown · no verified current target sample.".into());
            }
            if let Some(sensor) = finding
                .sensor
                .as_ref()
                .and_then(|id| view.sensors.iter().find(|row| row.id == *id))
            {
                lines.push(format!(
                    "Sensor at snapshot {} · {} · readings {} · errors {}",
                    clean(&sensor.id),
                    clean(&sensor.state),
                    count(sensor.readings),
                    count(sensor.errors)
                ));
                if let Some(reason) = &sensor.reason {
                    lines.push(clean(reason));
                }
            }
        }
        lines.join("\n")
    }

    fn sensors_body(&self, view: &DodSnapshot) -> String {
        let mut lines = vec![format!(
            "Sensor health · {} · {}",
            health_freshness(view),
            if view.verified_source {
                "verified system export"
            } else {
                "unverified source"
            },
        )];
        lines.push(health_schema(view));
        if view.sensors_truncated {
            lines.push("Some sensor rows were omitted from this snapshot.".into());
        }
        if view.current_health_stale() != Some(false) {
            lines.push("Current inventory unknown. Rows below are historical.".into());
        } else if let Some(expected) = &view.expected_sensors {
            let missing: Vec<_> = expected
                .iter()
                .filter(|id| !view.sensors.iter().any(|row| row.id == **id))
                .map(|id| clean(id))
                .collect();
            lines.push(format!(
                "Configured sensors · {} expected · {} missing",
                expected.len(),
                missing.len()
            ));
            if !missing.is_empty() {
                lines.push(missing.join(", "));
            }
        } else {
            lines.push("Configured sensor inventory unavailable.".to_owned());
        }
        if let Some(sensor) = view.sensors.get(self.selected) {
            let position = format!("Sensor {} of {}", self.selected + 1, view.sensors.len());
            if sensor.state == "not_present" {
                use harw_protocol::dod::SensorFamily;
                let family = match sensor.detail.as_ref().and_then(|detail| detail.family) {
                    Some(SensorFamily::Thermal) => Some("thermal"),
                    Some(SensorFamily::Gpu) => Some("gpu"),
                    _ => None,
                };
                lines.push(position);
                lines.push(crate::dod_view::not_present_line(
                    family,
                    &sensor.id,
                    sensor.reason.as_deref() == Some("virtual_machine"),
                ));
                return lines.join("\n");
            }
            lines.push(format!(
                "{position} · {} · {}",
                clean(&sensor.id),
                clean(&sensor.state),
            ));
            let last_ok = sensor
                .last_ok_unix
                .map_or_else(|| "unknown".into(), |time| time.to_string());
            lines.push(format!(
                "Readings {} · errors {} · last success {last_ok}",
                count(sensor.readings),
                count(sensor.errors),
            ));
            if let Some(reason) = &sensor.reason {
                lines.push(clean(reason));
            }
            lines.extend(detail::sensor(sensor.detail.as_ref()));
        } else {
            lines.push("No sensor rows in this snapshot.".into());
        }
        lines.join("\n")
    }

    fn inbox_body(&self, view: &DodSnapshot) -> String {
        let Some(inbox) = &view.inbox else {
            return "Inbox unavailable on this worker.".into();
        };
        let current = view.current_inbox();
        let mut lines = vec![format!(
            "Pending {} · {}{}",
            inbox.pending_total,
            if current {
                "current page"
            } else {
                "stale page"
            },
            if inbox.coverage_gap {
                " · coverage gap"
            } else {
                ""
            },
        )];
        if let Some(question) = inbox.questions.get(self.selected) {
            lines.push(format!(
                "Question {} of {} · {} · sensor {}",
                self.selected + 1,
                inbox.questions.len(),
                clean(question.severity()),
                clean(question.sensor())
            ));
            lines.push(format!(
                "Finding {} · expires {}",
                clean(question.finding_id()),
                question.expires_unix()
            ));
            lines.push(
                if self.may_answer() {
                    REVIEW_QUESTION
                } else {
                    INSPECT_QUESTION
                }
                .into(),
            );
        }
        if inbox.next.is_some() {
            lines.push("n Next page".into());
        }
        // Keep the selected question and its action visible on short screens.
        lines.push(counts::incidents(current, inbox.open_incidents));
        lines.join("\n")
    }

    fn decisions_body(&self, view: &DodSnapshot) -> String {
        if let Some(verdict) = view.verdicts.get(self.selected) {
            return format!(
                "Model advisory {} of {}\nFinding {} · record {}\n{} · {}\n{} · {}",
                self.selected + 1,
                view.verdicts.len(),
                clean(&verdict.finding_id),
                clean(&verdict.record_digest),
                clean(&verdict.classification),
                clean(&verdict.severity),
                verdict
                    .model
                    .as_deref()
                    .map_or_else(|| "model unknown".into(), clean),
                clean(&verdict.rationale)
            );
        }
        if let Some(receipt) = view.inbox.as_ref().and_then(|inbox| {
            inbox
                .answered
                .get(self.selected.saturating_sub(view.verdicts.len()))
        }) {
            return format!("Human triage answer\n{}", receipt_text(receipt));
        }
        match &view.verdict_state {
            Some(state) => format!(
                "Advisory export {} · no advisory verdict or human answer in the current page.",
                clean(state)
            ),
            None => "Advisory view unavailable. No human answer in the current inbox page.".into(),
        }
    }

    fn receipts_body(&self) -> String {
        let mut lines = Vec::new();
        if let Some((saved, record)) = self
            .saved
            .as_ref()
            .and_then(|saved| saved.get(self.selected).map(|record| (saved, record)))
        {
            lines.push(format!(
                "Saved unresolved {} of {}",
                self.selected + 1,
                saved.len()
            ));
            lines.push(format!(
                "Request {} · {}",
                clean(record.request_id()),
                choice(record.choice())
            ));
            lines.push(format!(
                "Finding {} · occurrence {}",
                clean(record.finding_id()),
                record.revision()
            ));
            lines.push(format!("Record {}", clean(record.record_digest())));
            lines.push(LOOK_UP_RECEIPT.into());
        } else if self.saved.is_none() {
            lines.push("Saved receipts unavailable. Press r to refresh.".into());
        } else {
            lines.push("No saved unresolved answer for this source and caller.".into());
        }
        if let Some(receipt) = &self.last_receipt {
            lines.push(String::new());
            lines.push(receipt_text(receipt));
        }
        lines.join("\n")
    }
}

fn health_freshness(view: &DodSnapshot) -> &'static str {
    match view.current_health_stale() {
        Some(false) => "current",
        Some(true) => "stale",
        None => "freshness unknown",
    }
}

fn health_schema(view: &DodSnapshot) -> String {
    match view.health_schema_version {
        Some(version) if view.health == "readable" => format!("Sentinel health schema {version}"),
        Some(version) => format!("Unsupported Sentinel health schema {version}"),
        None => "Sentinel health schema unknown".into(),
    }
}

fn action_line_is_visible(text: &str, body: Rect, labels: &[&str]) -> bool {
    if labels.is_empty() || body.width == 0 || body.height == 0 {
        return false;
    }
    for (index, line) in text.lines().enumerate() {
        if labels.contains(&line) {
            let prefix = text.lines().take(index + 1).collect::<Vec<_>>().join("\n");
            return Paragraph::new(prefix)
                .wrap(Wrap { trim: false })
                .line_count(body.width)
                <= usize::from(body.height);
        }
    }
    false
}

impl Drop for HostedDod {
    fn drop(&mut self) {
        if let Some(source) = &self.source {
            source.retire();
        }
    }
}

fn count(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

fn confirm_key(key: KeyEvent, drawn: Option<Instant>, captured: Option<Instant>) -> bool {
    key.kind == KeyEventKind::Press
        && key.code == KeyCode::Enter
        && key.modifiers.is_empty()
        && drawn
            .zip(captured)
            .is_some_and(|(painted, typed)| typed >= painted)
}

fn choice(answer: DodChoice) -> &'static str {
    match answer {
        DodChoice::AllowCurrent => "Allow current · skip triage for this occurrence",
        DodChoice::TreatAsLow => "Treat as low · skip current triage",
        DodChoice::TreatNormally => "Route through normal triage",
        _ => "Unknown choice",
    }
}

fn receipt_text(receipt: &DodReceipt) -> String {
    format!(
        "Recorded answer {} · {:?}\nFinding {} · record {}\n{} · accepted {}",
        clean(receipt.request_id()),
        receipt.disposition(),
        clean(receipt.finding_id()),
        clean(receipt.record_digest()),
        choice(receipt.choice()),
        receipt.accepted_unix()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crossterm::event::KeyModifiers;

    use super::*;

    #[test]
    fn dod_confirmation_requires_a_new_unmodified_press_after_the_exact_draw() {
        let drawn = Instant::now();
        let old = drawn - Duration::from_secs(1);
        let fresh = drawn + Duration::from_millis(10);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!confirm_key(enter, None, Some(fresh)));
        assert!(!confirm_key(enter, Some(drawn), Some(old)));
        assert!(!confirm_key(enter, Some(drawn), None));
        assert!(!confirm_key(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..enter
            },
            Some(drawn),
            Some(fresh)
        ));
        assert!(!confirm_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            Some(drawn),
            Some(fresh)
        ));
        assert!(confirm_key(enter, Some(drawn), Some(fresh)));
    }

    #[test]
    fn dod_row_action_requires_the_visible_selected_row() {
        let body = format!("Pending questions\nFinding abc\n{REVIEW_QUESTION}\nNext page");
        assert!(!action_line_is_visible(
            &body,
            Rect::new(0, 0, 40, 2),
            &[REVIEW_QUESTION]
        ));
        assert!(!action_line_is_visible(
            &body,
            Rect::new(0, 0, 16, 3),
            &[REVIEW_QUESTION]
        ));
        assert!(action_line_is_visible(
            &body,
            Rect::new(0, 0, 40, 3),
            &[REVIEW_QUESTION]
        ));
        assert!(!action_line_is_visible(
            &body,
            Rect::new(0, 0, 40, 5),
            &[LOOK_UP_RECEIPT]
        ));
    }

    #[test]
    fn dod_confirmation_requires_every_wrapped_review_line_after_scroll_or_reflow() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut review = ReviewScroll::default();
        let page = |top| ReviewPage {
            top,
            width: 40,
            height: 3,
            lines: 8,
        };

        review.did_draw(Some(page(0)), true);
        assert_eq!(review.reviewed_until, 3);
        assert!(!confirm_key(enter, review.drawn, Some(Instant::now())));
        review.scroll(KeyCode::PageDown);
        assert_eq!(review.top, 3);
        review.scroll(KeyCode::PageDown);
        assert_eq!(review.top, 3);

        review.did_draw(Some(page(5)), true);
        assert_eq!(review.reviewed_until, 3);
        assert!(!confirm_key(enter, review.drawn, Some(Instant::now())));
        review.did_draw(Some(page(3)), true);
        review.scroll(KeyCode::PageDown);
        assert_eq!(review.top, 5);
        let captured_before_final_draw = Instant::now() - Duration::from_secs(1);
        review.did_draw(Some(page(5)), true);
        assert_eq!(review.reviewed_until, 8);
        assert!(!confirm_key(
            enter,
            review.drawn,
            Some(captured_before_final_draw)
        ));
        assert!(confirm_key(enter, review.drawn, Some(Instant::now())));

        review.did_draw(
            Some(ReviewPage {
                width: 30,
                ..page(0)
            }),
            true,
        );
        assert_eq!(review.reviewed_until, 3);
        assert!(!confirm_key(enter, review.drawn, Some(Instant::now())));
    }
}
