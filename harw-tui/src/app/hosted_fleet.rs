//! Fleet status, custody preparation and human-confirmed control.

use std::{cell::Cell, sync::Arc, time::Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use harwness_sdk::{OperatorCommandProfile, fleet::FleetCoordinator};
use ratatui::{
    Frame,
    layout::Rect,
    widgets::{Block, Borders, Paragraph, Wrap},
};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::{
    history_cell::wrap_plain,
    hosted::{FleetPage, FleetPrepared, FleetReceiptRow, HostedConnector, HostedFleetSource},
    sanitize::sanitize_inline as clean,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Status,
    Receipts,
}

type Initial = (
    Arc<dyn HostedFleetSource>,
    Result<Vec<FleetReceiptRow>, String>,
);

enum Update {
    Initial(Result<Initial, String>),
    Status(Result<FleetPage, String>),
    Profiles(String, Result<Vec<OperatorCommandProfile>, String>),
    Prepared(Result<FleetPrepared, String>),
    Switch(Result<Arc<dyn HostedConnector>, String>),
    Receipt(Result<String, String>),
    Committed(
        Result<String, String>,
        Result<FleetPage, String>,
        Result<Vec<FleetReceiptRow>, String>,
    ),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: u16,
    rows: u16,
    pages: usize,
}

#[derive(Clone, Copy)]
struct Painted {
    layout: Layout,
    page: usize,
}

#[derive(Default)]
struct Review {
    page: usize,
    layout: Option<Layout>,
    seen: Vec<bool>,
    drawn: Option<Instant>,
}

impl Review {
    fn observed(&mut self, mark: Painted, at: Instant) {
        if self.layout != Some(mark.layout) {
            self.layout = Some(mark.layout);
            self.seen = vec![false; mark.layout.pages];
            self.drawn = None;
        }
        self.page = mark.page;
        self.seen[mark.page] = true;
        self.drawn.get_or_insert(at);
    }

    fn move_page(&mut self, forward: bool) {
        if let Some(layout) = self.layout {
            self.page = if forward {
                (self.page + 1).min(layout.pages - 1)
            } else {
                self.page.saturating_sub(1)
            };
            self.drawn = None;
        }
    }

    fn confirms(&self, key: KeyEvent, captured: Option<Instant>) -> bool {
        key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .layout
                .is_some_and(|layout| self.page + 1 == layout.pages)
            && !self.seen.is_empty()
            && self.seen.iter().all(|seen| *seen)
            && self
                .drawn
                .zip(captured)
                .is_some_and(|(drawn, read)| read >= drawn)
    }
}

struct Draft {
    prepared: FleetPrepared,
    review: Review,
}

struct Profiles {
    worker: String,
    list: Vec<OperatorCommandProfile>,
    selected: usize,
}

#[derive(Default)]
pub(super) struct FleetTick {
    pub(super) redraw: bool,
    pub(super) switch: Option<Arc<dyn HostedConnector>>,
}

pub(super) struct HostedFleet {
    execution: String,
    source: Option<Arc<dyn HostedFleetSource>>,
    pending: Option<Pending>,
    snapshot: Option<FleetPage>,
    receipts: Vec<FleetReceiptRow>,
    tab: Tab,
    selected: usize,
    profiles: Option<Profiles>,
    draft: Option<Draft>,
    painted: Cell<Option<Painted>>,
    notice: String,
}

impl std::fmt::Debug for HostedFleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostedFleet").finish_non_exhaustive()
    }
}

impl HostedFleet {
    pub(super) fn open(connector: Arc<dyn HostedConnector>) -> Self {
        let execution = format!("{} · {}", clean(connector.alias()), clean(connector.node()));
        let pending = Pending::start(async move {
            Update::Initial(
                async {
                    let source = connector.fleet().await?;
                    let receipts = source.receipts().await;
                    Ok((source, receipts))
                }
                .await,
            )
        });
        Self {
            execution,
            source: None,
            pending: Some(pending),
            snapshot: None,
            receipts: Vec::new(),
            tab: Tab::Status,
            selected: 0,
            profiles: None,
            draft: None,
            painted: Cell::new(None),
            notice: "Reading the pinned Fleet coordinator…".into(),
        }
    }

    pub(super) fn poll(&mut self) -> FleetTick {
        let Some(pending) = self.pending.as_mut() else {
            return FleetTick::default();
        };
        let update = match pending.updates.try_recv() {
            Ok(update) => update,
            Err(oneshot::error::TryRecvError::Empty) => return FleetTick::default(),
            Err(oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                self.notice = "The Fleet operation ended. Look up any saved receipt.".into();
                return FleetTick {
                    redraw: true,
                    switch: None,
                };
            }
        };
        self.pending = None;
        self.notice.clear();
        let switch = match update {
            Update::Initial(Ok((source, receipts))) => {
                self.source = Some(source.clone());
                self.waiting("Reading the pinned Fleet coordinator…", async move {
                    Update::Status(source.status().await)
                });
                self.apply_receipts(receipts);
                None
            }
            Update::Initial(Err(error)) => {
                self.notice = error;
                None
            }
            Update::Status(status) => {
                self.apply_status(status);
                None
            }
            Update::Profiles(worker, Ok(list)) => {
                if list.is_empty() {
                    self.notice = "This worker did not grant a fixed C1 profile.".into();
                } else {
                    self.profiles = Some(Profiles {
                        worker,
                        list,
                        selected: 0,
                    });
                }
                None
            }
            Update::Profiles(_, Err(error))
            | Update::Prepared(Err(error))
            | Update::Switch(Err(error))
            | Update::Receipt(Err(error)) => {
                self.notice = error;
                None
            }
            Update::Prepared(Ok(prepared)) => {
                self.draft = Some(Draft {
                    prepared,
                    review: Review::default(),
                });
                self.painted.set(None);
                None
            }
            Update::Switch(Ok(source)) => Some(source),
            Update::Receipt(Ok(text)) => {
                self.notice = text;
                None
            }
            Update::Committed(result, status, receipts) => {
                self.notice = match result {
                    Ok(text) | Err(text) => text,
                };
                self.apply_status(status);
                self.apply_receipts(receipts);
                self.tab = Tab::Receipts;
                self.selected = 0;
                None
            }
        };
        FleetTick {
            redraw: true,
            switch,
        }
    }

    fn add_notice(&mut self, message: &str) {
        if !self.notice.is_empty() {
            self.notice.push_str("\n");
        }
        self.notice.push_str(message);
    }

    fn apply_status(&mut self, status: Result<FleetPage, String>) {
        self.snapshot = match status {
            Ok(status) => Some(status),
            Err(error) => {
                self.add_notice(&error);
                None
            }
        };
        self.selected = 0;
    }

    fn apply_receipts(&mut self, receipts: Result<Vec<FleetReceiptRow>, String>) {
        match receipts {
            Ok(receipts) => self.receipts = receipts,
            Err(error) => {
                self.receipts.clear();
                self.add_notice(&error);
            }
        }
    }

    /// Returns true to close the pane.
    pub(super) fn key(&mut self, key: KeyEvent, captured: Option<Instant>) -> bool {
        if let Some(draft) = self.draft.as_mut() {
            if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
                return false;
            }
            match key.code {
                KeyCode::Esc => self.draft = None,
                KeyCode::PageUp => draft.review.move_page(false),
                KeyCode::PageDown => draft.review.move_page(true),
                KeyCode::Enter if draft.review.confirms(key, captured) => {
                    if let Some(draft) = self.draft.take()
                        && let Some(source) = self.source.clone()
                    {
                        self.notice = "Submitting the exact reviewed Fleet operation…".into();
                        self.pending = Some(Pending::start(async move {
                            let outcome = draft.prepared.action.commit().await;
                            let receipts = source.receipts().await;
                            let status = source.status().await;
                            Update::Committed(outcome, status, receipts)
                        }));
                    }
                }
                _ => {}
            }
            return false;
        }
        if self.pending.is_some() {
            if key.code == KeyCode::Tab {
                self.tab = if self.tab == Tab::Status {
                    Tab::Receipts
                } else {
                    Tab::Status
                };
                self.selected = 0;
            }
            return key.code == KeyCode::Esc;
        }
        if self.profiles.is_some() {
            self.profile_key(key);
            return false;
        }
        if key.code == KeyCode::Esc {
            return true;
        }
        let source = self.source.clone();
        let selected_worker = self
            .snapshot
            .as_ref()
            .and_then(|view| view.workers.get(self.selected));
        match key.code {
            KeyCode::Tab => {
                self.tab = if self.tab == Tab::Status {
                    Tab::Receipts
                } else {
                    Tab::Status
                };
                self.selected = 0;
                self.notice.clear();
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.rows().saturating_sub(1)),
            KeyCode::Char('r') if key.kind == KeyEventKind::Press => {
                if let Some(source) = source {
                    self.waiting("Refreshing verified Fleet status…", async move {
                        Update::Status(source.status().await)
                    });
                }
            }
            KeyCode::Char('h') if self.tab == Tab::Status && key.kind == KeyEventKind::Press => {
                if let Some(source) = source {
                    self.waiting("Checking the original local preparation…", async move {
                        Update::Prepared(source.prepare_handover().await)
                    });
                }
            }
            KeyCode::Char('p') if self.tab == Tab::Status && key.kind == KeyEventKind::Press => {
                if let (Some(source), Some(worker)) =
                    (source, selected_worker.filter(|row| row.selectable))
                {
                    let node = worker.node.clone();
                    self.waiting("Checking independent C1 admission…", async move {
                        let profiles = source.process_profiles(node.clone()).await;
                        Update::Profiles(node, profiles)
                    });
                } else {
                    self.notice =
                        "Select a verified adopted worker before inspecting fixed C1 profiles."
                            .into();
                }
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => match self.tab {
                Tab::Status => {
                    if let (Some(source), Some(worker)) =
                        (source, selected_worker.filter(|row| row.selectable))
                    {
                        let node = worker.node.clone();
                        self.waiting(
                            "Verifying this worker and its exact session pin…",
                            async move { Update::Switch(source.worker(node).await) },
                        );
                    } else {
                        self.notice =
                            "The selected worker has no current, exact local session binding."
                                .into();
                    }
                }
                Tab::Receipts => {
                    if let (Some(source), Some(receipt)) =
                        (source, self.receipts.get(self.selected))
                    {
                        let id = receipt.id.clone();
                        self.waiting(
                            "Looking up the original operation without resubmitting…",
                            async move { Update::Receipt(source.lookup(id).await) },
                        );
                    }
                }
            },
            _ => {}
        }
        false
    }

    fn profile_key(&mut self, key: KeyEvent) {
        let Some(profiles) = self.profiles.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.profiles = None,
            KeyCode::Up => profiles.selected = profiles.selected.saturating_sub(1),
            KeyCode::Down => {
                profiles.selected =
                    (profiles.selected + 1).min(profiles.list.len().saturating_sub(1))
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if let Some(source) = self.source.clone()
                    && let Some(profile) = profiles.list.get(profiles.selected)
                {
                    let worker = profiles.worker.clone();
                    let profile = profile.id.clone();
                    self.profiles = None;
                    self.waiting("Preparing the exact fixed C1 offer…", async move {
                        Update::Prepared(source.prepare_process(worker, profile).await)
                    });
                }
            }
            _ => {}
        }
    }

    fn waiting(&mut self, label: &str, work: impl Future<Output = Update> + Send + 'static) {
        self.notice = label.into();
        self.pending = Some(Pending::start(work));
    }

    pub(super) fn invalidate_draw(&mut self) {
        self.painted.set(None);
        if let Some(draft) = self.draft.as_mut() {
            draft.review = Review::default();
        }
    }

    pub(super) fn did_draw(&mut self) {
        if let Some(draft) = self.draft.as_mut() {
            if let Some(mark) = self.painted.take() {
                draft.review.observed(mark, Instant::now());
            } else {
                draft.review.drawn = None;
            }
        }
    }

    fn rows(&self) -> usize {
        match self.tab {
            Tab::Status => self.snapshot.as_ref().map_or(0, |view| view.workers.len()),
            Tab::Receipts => self.receipts.len(),
        }
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let border = Block::default().borders(Borders::ALL).title("Fleet");
        let inner = border.inner(area);
        frame.render_widget(border, area);
        self.painted.set(None);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if let Some(draft) = self.draft.as_ref() {
            self.render_review(frame, inner, draft);
            return;
        }
        let footer_rows = inner.height.min(2);
        let body = Rect::new(inner.x, inner.y, inner.width, inner.height - footer_rows);
        let footer = Rect::new(inner.x, body.bottom(), inner.width, footer_rows);
        let (text, hint) = if let Some(profiles) = self.profiles.as_ref() {
            let info = profiles
                .list
                .get(profiles.selected)
                .map_or_else(String::new, |profile| {
                    format!(
                        "Fixed C1 profiles on {}\n{} of {} · {}\nAccount {} · directory {}",
                        clean(&profiles.worker),
                        profiles.selected + 1,
                        profiles.list.len(),
                        clean(&profile.id),
                        clean(&profile.account),
                        clean(&profile.cwd),
                    )
                });
            (
                info,
                "↑/↓ Select profile · Enter Review exact offer · Esc Back",
            )
        } else {
            match self.tab {
                Tab::Status => (
                    self.status_text(),
                    "↑/↓ Worker · Enter Select · h Use this device · p Fixed process · r Refresh · Tab Receipts",
                ),
                Tab::Receipts => (
                    self.receipt_text(),
                    "↑/↓ Receipt · Enter Look up · Tab Status · Esc Back",
                ),
            }
        };
        let notice = self
            .notice
            .lines()
            .map(clean)
            .collect::<Vec<_>>()
            .join("\n");
        let visible = if notice.is_empty() {
            text
        } else {
            format!("{notice}\n\n{text}")
        };
        frame.render_widget(Paragraph::new(visible).wrap(Wrap { trim: false }), body);
        frame.render_widget(Paragraph::new(hint).wrap(Wrap { trim: false }), footer);
    }

    fn render_review(&self, frame: &mut Frame<'_>, area: Rect, draft: &Draft) {
        if area.height < 4 || area.width < 32 {
            frame.render_widget(
                Paragraph::new("Enlarge the viewport to review this operation."),
                area,
            );
            return;
        }
        let rows = area.height - 2;
        let lines = draft
            .prepared
            .confirmation
            .iter()
            .flat_map(|line| wrap_plain(&clean(line), area.width))
            .collect::<Vec<_>>();
        if lines.is_empty() {
            frame.render_widget(
                Paragraph::new("This operation has no reviewable metadata."),
                area,
            );
            return;
        }
        let pages = lines.len().div_ceil(usize::from(rows)).max(1);
        let page = draft.review.page.min(pages - 1);
        let from = page * usize::from(rows);
        let to = (from + usize::from(rows)).min(lines.len());
        frame.render_widget(
            Paragraph::new(lines[from..to].to_vec()),
            Rect::new(area.x, area.y, area.width, rows),
        );
        let layout = Layout {
            width: area.width,
            rows,
            pages,
        };
        let ready = page + 1 == pages
            && draft.review.layout == Some(layout)
            && draft
                .review
                .seen
                .iter()
                .enumerate()
                .all(|(index, seen)| *seen || index == page);
        let label = if ready || pages == 1 {
            "Enter Confirm exact operation"
        } else {
            "Review each page to confirm"
        };
        frame.render_widget(
            Paragraph::new(format!(
                "Page {}/{} · PgUp/PgDn · Esc\n{label}",
                page + 1,
                pages,
            ))
            .wrap(Wrap { trim: false }),
            Rect::new(area.x, area.y + rows, area.width, 2),
        );
        self.painted.set(Some(Painted { layout, page }));
    }

    fn status_text(&self) -> String {
        let Some(status) = self.snapshot.as_ref() else {
            return format!(
                "Execution worker {}\nNo verified Fleet snapshot.",
                self.execution
            );
        };
        let coordinator = match status.coordinator {
            FleetCoordinator::Active(generation) => format!("active generation {generation}"),
            FleetCoordinator::Fencing => "fencing workers for a pending handover".into(),
            FleetCoordinator::Withdrawn => "withdrawn".into(),
            FleetCoordinator::Standby => "standby".into(),
            _ => "unknown".into(),
        };
        let mut lines = vec![
            format!("Execution worker {}", self.execution),
            format!(
                "Fleet {} · revision {}",
                clean(&status.fleet),
                status.revision
            ),
            format!(
                "Coordinator {} ({}) · {coordinator}",
                clean(&status.hub.alias),
                clean(&status.hub.node)
            ),
            format!("Coordinator pin {}", clean(&status.hub.pin)),
            format!("Coordinator Onion route {}", clean(&status.hub.onion)),
        ];
        if let Some(worker) = status.workers.get(self.selected) {
            lines.push(format!(
                "Worker {} of {} · {} · {}",
                self.selected + 1,
                status.workers.len(),
                clean(&worker.node),
                worker
                    .alias
                    .as_deref()
                    .map_or_else(|| "no local profile".into(), clean)
            ));
            lines.push(format!(
                "{} · adopted generation {} · {}",
                if worker.revoked {
                    "revoked"
                } else {
                    "enrolled"
                },
                worker
                    .adopted_generation
                    .map_or_else(|| "unconfirmed".into(), |value| value.to_string()),
                if worker.selectable {
                    "exact local session profile"
                } else {
                    "selection unavailable"
                }
            ));
            lines.push(format!("Worker pin {}", clean(&worker.pin)));
            lines.push(format!("Worker control {}", clean(&worker.control)));
        } else {
            lines.push("No workers in this verified snapshot.".into());
        }
        if let Some(candidate) = status.candidate.as_ref() {
            lines.push(format!(
                "Prepared local role {} ({})",
                clean(&candidate.alias),
                clean(&candidate.node)
            ));
        }
        lines.push(clean(&status.preparation));
        lines.join("\n")
    }

    fn receipt_text(&self) -> String {
        self.receipts.get(self.selected).map_or_else(
            || "No saved Fleet receipt for this enrolled device and Fleet.".into(),
            |receipt| {
                format!(
                    "Saved receipt {} of {}\n{}\nOriginal request {}",
                    self.selected + 1,
                    self.receipts.len(),
                    clean(&receipt.title),
                    clean(&receipt.id)
                )
            },
        )
    }
}

impl Drop for HostedFleet {
    fn drop(&mut self) {
        if let Some(source) = self.source.as_ref() {
            source.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use crossterm::event::KeyModifiers;
    use harwness_sdk::OperatorCommandProfile;
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::hosted::{FleetFuture, PreparedFleetAction};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct ScriptedAction(Arc<AtomicUsize>);

    impl PreparedFleetAction for ScriptedAction {
        fn commit(self: Box<Self>) -> FleetFuture<'static, String> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok("original scripted receipt".into())
            })
        }
    }

    struct ScriptedSource(Arc<AtomicUsize>);

    impl HostedFleetSource for ScriptedSource {
        fn status(&self) -> FleetFuture<'_, FleetPage> {
            Box::pin(async { Err("no live host in fixture".into()) })
        }

        fn worker(&self, _: String) -> FleetFuture<'_, Arc<dyn HostedConnector>> {
            Box::pin(async {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err("scripted worker observation".into())
            })
        }

        fn prepare_handover(&self) -> FleetFuture<'_, FleetPrepared> {
            Box::pin(async { Err("fixture uses explicit prepared action only".into()) })
        }

        fn process_profiles(&self, _: String) -> FleetFuture<'_, Vec<OperatorCommandProfile>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn prepare_process(&self, _: String, _: String) -> FleetFuture<'_, FleetPrepared> {
            Box::pin(async { Err("fixture creates no C1 offer".into()) })
        }

        fn receipts(&self) -> FleetFuture<'_, Vec<FleetReceiptRow>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn lookup(&self, _: String) -> FleetFuture<'_, String> {
            Box::pin(async { Ok("original scripted receipt".into()) })
        }

        fn retire(&self) {}
    }

    fn pane(source: Arc<dyn HostedFleetSource>) -> HostedFleet {
        HostedFleet {
            execution: "execution worker".into(),
            source: Some(source),
            pending: None,
            snapshot: None,
            receipts: Vec::new(),
            tab: Tab::Status,
            selected: 0,
            profiles: None,
            draft: None,
            painted: Cell::new(None),
            notice: String::new(),
        }
    }

    #[tokio::test]
    async fn fleet_fullscreen_requires_every_review_page_before_one_dispatch() -> TestResult {
        let changes = Arc::new(AtomicUsize::new(0));
        let read = Arc::new(AtomicUsize::new(0));
        let mut view = pane(Arc::new(ScriptedSource(read)));
        view.draft = Some(Draft {
            prepared: FleetPrepared {
                confirmation: (1..=8)
                    .map(|row| format!("Exact proof row {row}"))
                    .collect(),
                action: Box::new(ScriptedAction(changes.clone())),
            },
            review: Review::default(),
        });
        let mut terminal = Terminal::new(TestBackend::new(70, 8))?;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let older = Instant::now() - Duration::from_secs(1);
        assert!(!view.key(enter, Some(older)));
        assert!(view.pending.is_none());
        terminal.draw(|frame| view.render(frame))?;
        view.did_draw();
        assert!(!view.key(enter, Some(Instant::now())));
        assert!(view.pending.is_none());
        assert!(!view.key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            Some(Instant::now())
        ));
        terminal.draw(|frame| view.render(frame))?;
        view.did_draw();
        assert!(!view.key(enter, Some(older)));
        assert!(view.pending.is_none());
        assert_eq!(changes.load(Ordering::SeqCst), 0);
        assert!(!view.key(enter, Some(Instant::now())));
        assert!(!view.key(enter, Some(Instant::now())));
        let pending = view
            .pending
            .as_mut()
            .ok_or("prepared effect was not dispatched")?;
        let update = tokio::time::timeout(Duration::from_secs(1), &mut pending.updates).await??;
        assert!(matches!(update, Update::Committed(Ok(_), _, _)));
        assert_eq!(changes.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn fleet_worker_enter_only_requests_exact_source_selection() -> TestResult {
        use crate::hosted::{FleetPeerView, FleetWorkerView};

        let selects = Arc::new(AtomicUsize::new(0));
        let mut view = pane(Arc::new(ScriptedSource(selects.clone())));
        view.snapshot = Some(FleetPage {
            fleet: "test".into(),
            hub: FleetPeerView {
                alias: "test-hub".into(),
                node: "hub".into(),
                pin: "pin".into(),
                onion: "control".into(),
            },
            coordinator: FleetCoordinator::Active(1),
            revision: 1,
            workers: vec![FleetWorkerView {
                node: "worker".into(),
                pin: "worker-pin".into(),
                control: "worker-control".into(),
                alias: Some("worker-alias".into()),
                adopted_generation: Some(1),
                revoked: false,
                selectable: true,
            }],
            candidate: None,
            preparation: "No local preparation".into(),
        });
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!view.key(enter, Some(Instant::now())));
        let pending = view.pending.as_mut().ok_or("missing source selection")?;
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(1), &mut pending.updates).await??,
            Update::Switch(Err(reason)) if reason == "scripted worker observation")
        );
        assert_eq!(selects.load(Ordering::SeqCst), 1);
        assert!(view.draft.is_none());
        Ok(())
    }

    #[test]
    fn fleet_resize_or_pending_confirmation_cannot_reuse_old_visible_input() {
        let now = Instant::now();
        let mut draft = Review::default();
        let layout = Layout {
            width: 70,
            rows: 4,
            pages: 2,
        };
        draft.observed(Painted { layout, page: 1 }, now);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(!draft.confirms(enter, Some(now)));
        draft.observed(Painted { layout, page: 0 }, now);
        draft.observed(Painted { layout, page: 1 }, now);
        assert!(draft.confirms(enter, Some(now)));
        draft.observed(
            Painted {
                layout: Layout {
                    width: 60,
                    ..layout
                },
                page: 1,
            },
            now,
        );
        assert!(!draft.confirms(enter, Some(now)));
        assert!(!draft.confirms(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..enter
            },
            Some(now)
        ));
    }
}
