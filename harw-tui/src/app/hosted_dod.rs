//! Human-operated security pane for the current pinned hosted visit.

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

use crate::hosted::{HostedConnector, HostedDodSource};
use crate::sanitize::sanitize_inline as clean;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Findings,
    Inbox,
    Decisions,
    Receipts,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Self::Findings => Self::Inbox,
            Self::Inbox => Self::Decisions,
            Self::Decisions => Self::Receipts,
            Self::Receipts => Self::Findings,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Findings => "Findings",
            Self::Inbox => "Inbox",
            Self::Decisions => "Decisions",
            Self::Receipts => "Receipts",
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
    Open(Result<(Arc<dyn HostedDodSource>, Saved), String>),
    Read(Read),
    Sent(Result<DodReceipt, String>, Saved),
    LookedUp(Result<Option<DodReceipt>, String>, Saved),
}

struct Draft {
    question: DodQuestion,
    answer: Option<DodAnswerIntent>,
    drawn: Option<Instant>,
}

pub(super) struct HostedDod {
    label: String,
    source: Option<Arc<dyn HostedDodSource>>,
    pending: Option<Pending>,
    snapshot: Option<DodSnapshot>,
    saved: Vec<DodRecovery>,
    last_receipt: Option<DodReceipt>,
    tab: Tab,
    selected: usize,
    draft: Option<Draft>,
    painted: Cell<bool>,
    notice: String,
}

impl std::fmt::Debug for HostedDod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedDod").finish_non_exhaustive()
    }
}

impl HostedDod {
    pub(super) fn open(connector: Arc<dyn HostedConnector>) -> Self {
        let label = format!("{} · {}", clean(connector.alias()), clean(connector.node()));
        let pending = Pending::start(async move {
            Update::Open(
                async {
                    let source = connector.dod().await?;
                    let saved = source.saved().await;
                    Ok((source, saved))
                }
                .await,
            )
        });
        Self {
            label,
            source: None,
            pending: Some(pending),
            snapshot: None,
            saved: Vec::new(),
            last_receipt: None,
            tab: Tab::Findings,
            selected: 0,
            draft: None,
            painted: Cell::new(false),
            notice: "Reading the pinned DoD source…".into(),
        }
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        let update = match pending.updates.try_recv() {
            Ok(update) => update,
            Err(oneshot::error::TryRecvError::Empty) => return false,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                self.notice = "The DoD request ended. Refresh or look up a saved receipt.".into();
                return true;
            }
        };
        self.pending = None;
        self.notice.clear();
        match update {
            Update::Open(Ok((source, saved))) => {
                self.source = Some(source);
                self.read(None);
                self.apply_saved(saved);
            }
            Update::Open(Err(error)) => self.notice = error,
            Update::Read(read) => self.apply_read(read),
            Update::Sent(result, saved) => {
                self.snapshot = None;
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
        self.snapshot = match result {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                self.add_notice(&error);
                None
            }
        };
        self.selected = 0;
    }

    fn apply_saved(&mut self, saved: Saved) {
        match saved {
            Ok(saved) => self.saved = saved,
            Err(error) => {
                self.saved.clear();
                self.add_notice(&format!("Saved receipts unavailable. {error}"));
            }
        }
    }

    fn read(&mut self, after: Option<DodPageCursor>) {
        if let Some(source) = self.source.clone() {
            self.notice = "Refreshing the pinned DoD source…".into();
            self.pending = Some(Pending::start(async move {
                Update::Read(source.read(after).await)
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
        let Some(row) = self.saved.get(self.selected) else {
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
        if self.draft.is_some() {
            self.draft_key(key, captured);
            return false;
        }
        if key.code == KeyCode::Esc {
            return true;
        }
        if key.code == KeyCode::Tab {
            self.tab = self.tab.next();
            self.selected = 0;
            return false;
        }
        if self.pending.is_some() {
            return false;
        }
        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.rows().saturating_sub(1)),
            KeyCode::Char('r') if key.kind == KeyEventKind::Press => self.read(None),
            KeyCode::Char('n') if key.kind == KeyEventKind::Press && self.tab == Tab::Inbox => {
                if let Some(next) = self
                    .snapshot
                    .as_ref()
                    .and_then(|view| view.inbox.as_ref())
                    .and_then(|inbox| inbox.next.clone())
                {
                    self.read(Some(next));
                }
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => match self.tab {
                Tab::Inbox => {
                    let question = self
                        .snapshot
                        .as_ref()
                        .and_then(|view| view.inbox.as_ref())
                        .and_then(|inbox| inbox.questions.get(self.selected))
                        .cloned();
                    if let Some(question) = question {
                        self.draft = Some(Draft {
                            question,
                            answer: None,
                            drawn: None,
                        });
                        self.painted.set(false);
                    }
                }
                Tab::Receipts => self.lookup(),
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
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let choice = match key.code {
            KeyCode::Esc => {
                self.draft = None;
                return;
            }
            KeyCode::Enter if confirm_key(key, draft.drawn, captured) => {
                let intent = draft.answer.take();
                self.draft = None;
                if let Some(intent) = intent {
                    self.answer(intent);
                }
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
        draft.drawn = None;
        self.painted.set(false);
    }

    pub(super) fn invalidate_draw(&mut self) {
        self.painted.set(false);
        if let Some(draft) = self.draft.as_mut() {
            draft.drawn = None;
        }
    }

    pub(super) fn did_draw(&mut self) {
        if let Some(draft) = self.draft.as_mut() {
            if self.painted.replace(false) {
                draft.drawn.get_or_insert_with(Instant::now);
            } else {
                draft.drawn = None;
            }
        }
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::Findings => self.snapshot.as_ref().map_or(0, |view| view.findings.len()),
            Tab::Inbox => self
                .snapshot
                .as_ref()
                .and_then(|view| view.inbox.as_ref())
                .map_or(0, |inbox| inbox.questions.len()),
            Tab::Decisions => self.snapshot.as_ref().map_or(0, |view| {
                view.verdicts.len() + view.inbox.as_ref().map_or(0, |inbox| inbox.answered.len())
            }),
            Tab::Receipts => self.saved.len(),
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
        self.painted.set(false);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(draft) = self.draft.as_ref() {
            let text = self.confirmation(draft);
            let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
            let fits = paragraph.line_count(inner.width) <= usize::from(inner.height);
            self.painted.set(fits && draft.answer.is_some());
            if fits {
                frame.render_widget(paragraph, inner);
            } else {
                frame.render_widget(
                    Paragraph::new("Enlarge the viewport to review the complete answer."),
                    inner,
                );
            }
            return;
        }
        let body = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(2),
        );
        let text = self.body();
        frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), body);
        let footer = Rect::new(inner.x, body.bottom(), inner.width, inner.height.min(2));
        frame.render_widget(Paragraph::new(format!(
            "{}\nTab Change view · ↑/↓ Select · Enter Inspect/lookup · r Refresh · n Next inbox page · Esc Back",
            clean(&self.notice)
        )), footer);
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
        } else if question.answer_available() {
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
            return "No current DoD view. Press r to refresh.".into();
        };
        match self.tab {
            Tab::Findings => self.findings_body(view),
            Tab::Inbox => self.inbox_body(view),
            Tab::Decisions => self.decisions_body(view),
            Tab::Receipts => String::new(),
        }
    }

    fn findings_body(&self, view: &DodSnapshot) -> String {
        let freshness = match view.health_stale {
            Some(false) => "current",
            Some(true) => "stale",
            None => "freshness unknown",
        };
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
        if !view.installed {
            lines.push("DoD producer is not installed.".into());
        }
        if let Some(coverage) = &view.coverage {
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
            lines.push(format!("Dispatcher · {}", clean(status)));
        }
        if let Some(probes) = &view.probes {
            lines.push(format!(
                "IPC probes · connected {} · events {} · drops {} · rejected {} · decode errors {}",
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
            if let Some(sensor) = finding
                .sensor
                .as_ref()
                .and_then(|id| view.sensors.iter().find(|row| row.id == *id))
            {
                lines.push(format!(
                    "Sensor {} · {} · readings {} · errors {}",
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

    fn inbox_body(&self, view: &DodSnapshot) -> String {
        let Some(inbox) = &view.inbox else {
            return "Inbox unavailable on this worker.".into();
        };
        let mut lines = vec![format!(
            "Pending {} · {}{}",
            inbox.pending_total,
            if inbox.current {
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
                if question.answer_available() {
                    "Enter Review and choose answer"
                } else {
                    "Enter Inspect metadata"
                }
                .into(),
            );
        }
        if inbox.next.is_some() {
            lines.push("n Next question page".into());
        }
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
        if let Some(receipt) = &self.last_receipt {
            lines.push(receipt_text(receipt));
            lines.push(String::new());
        }
        if let Some(record) = self.saved.get(self.selected) {
            lines.push(format!(
                "Saved unresolved {} of {}",
                self.selected + 1,
                self.saved.len()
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
            lines.push("Enter Look up this saved request".into());
        } else {
            lines.push("No saved unresolved answer for this source and caller.".into());
        }
        lines.join("\n")
    }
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
}
