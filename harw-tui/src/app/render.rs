//! Body composition of the viewport (PL-97 C2/C3, §3.3.3 "Refactor boundary").
//!
//! [`compose_body`] classifies the terminal once per frame with
//! [`crate::panes::classify_mission`] (every orientation) and lays out and
//! draws everything between the overlays and the status line:
//!
//! - **Portrait stack** (C2): Active Agents | Active Jobs (two square
//!   windows, never combined), the bordered Reasoning window (the mixed,
//!   time-ordered stream of all agents) and the Finished / Failed strip above
//!   the full-width chat.
//! - **Three-column landscape** (C3, PL-94 anchors): five separately
//!   bordered windows -- the chat left and widest, Finished / Failed
//!   top-centre with LIVE below it, Active Agents above Active Jobs in the far
//!   right column; the explorer left of the chat and the workbench below the
//!   jobs where the geometry places them. LIVE is focusable and scrollable
//!   there and shows the agent detail in place (`Alt+L`).
//! - **Shallow landscape** (C3): today's wide side column with the agents
//!   stacked above the jobs, a one-row Finished strip and a header-only LIVE
//!   strip above the chat.
//! - **Compact summary**, a maximized panel (`F11`, detail view) and hidden
//!   windows in the portrait stack: the side column / one-line summary as
//!   before; the summary line leads with the `Agents n · Jobs n · Done
//!   ok/✗failed` counters (C3).
//!
//! With the personal Assistant pane open ([`super::assistant_pane`]) this
//! composition gets the columns left of the pane; on a narrow terminal the
//! focused pane takes the place of the chat instead, until a question of the
//! chat is open. Status line and composer always keep the full width.
//!
//! It returns the chat, status and composer areas so `render_viewport` reads
//! overlay → body → status → composer, and records the mouse regions of the
//! frame ([`scroll_routing::FrameRegions`]).

use crate::i18n::{tr, tr_args};
use std::time::Instant;

use harw_tui_layout::MissionPlacement;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget};

use super::{ChatApp, assistant_pane, chat_modal_active, render_explorer_panel, scroll_routing};
use crate::agent_monitor::AgentLive;
use crate::mission::agents_window::{self, AgentsArea};
use crate::mission::projection::{self, TerminalRow};
use crate::mission::{WindowUi, finished_window, jobs_window, live_window};
use crate::panes::{MissionAreas, MissionPresence, MissionRows, PaneFocus, PanelState};
use crate::status_line::fit_width;
use crate::style::{self, Theme};

/// Status hint while the workbench is switched on (`F5`) but the current
/// placement has no room for it (PL-97 C3).
pub(super) const WORKBENCH_HIDDEN_HINT: &str = " · Workbench: not enough space";

/// Title of the chat window in the three-column landscape.
const CHAT_TITLE: &str = " Chat ";

/// Heights `render_viewport` reserves below the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BodyRows {
    /// Rows occupied by the independent operator command pane.
    pub(super) top_rows: u16,
    /// Status line rows.
    pub(super) status_rows: u16,
    /// Composer rows (or the height of the dialog replacing it).
    pub(super) input_height: u16,
    /// Rows the chat keeps at least next to the queue block.
    pub(super) history_min: u16,
    /// A dialog replaces the composer (mouse routing).
    pub(super) dialog_open: bool,
    /// Rows below the composer kept free for the agent counts footer (0 or 1).
    pub(super) footer_rows: u16,
}

impl BodyRows {
    /// The frame area the body may use: everything above the footer rows.
    fn body_area(self, frame: &Frame<'_>) -> Rect {
        let area = frame.area();
        Rect::new(
            area.x,
            area.y.saturating_add(self.top_rows),
            area.width,
            area.height
                .saturating_sub(self.footer_rows)
                .saturating_sub(self.top_rows),
        )
    }
}

/// Areas the rest of `render_viewport` draws into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BodyAreas {
    /// Chat history.
    pub(super) history: Rect,
    /// Status line(s).
    pub(super) status: Rect,
    /// Composer or the dialog replacing it.
    pub(super) input: Rect,
    /// Status hint of this frame ([`WORKBENCH_HIDDEN_HINT`], a hint of the
    /// Assistant pane without room beside the chat, or empty). The status
    /// line drops it early, so nothing essential may depend on it alone.
    pub(super) workbench_hint: &'static str,
}

/// What the Mission Control windows show in this frame; computed once and
/// shared by the geometry (wanted rows) and the renderers.
struct MissionContent<'a> {
    /// LIVE source agent and whether it is pinned.
    source: Option<(&'a AgentLive, bool)>,
    /// Start of the source's current tool call.
    tool_started: Option<Instant>,
    /// LIVE content for a strip as wide as the terminal (the geometry input;
    /// the shallow strip and the landscape window build their own for their
    /// width, the portrait stack draws the Reasoning feed instead).
    live: live_window::LiveView,
    /// Finished / Failed aggregate rows.
    finished: Vec<TerminalRow>,
    /// Compact status retained for agent overrides and shallow layouts.
    work_driver: Option<String>,
    /// Whether `live` holds the active WorkDriver body.
    work_driver_body: bool,
    /// Reference time of the frame.
    now: Instant,
}

impl<'a> MissionContent<'a> {
    fn new(app: &'a ChatApp, width: u16, now: Instant) -> Self {
        let source = app
            .monitoring
            .mission
            .live_source(&app.monitoring.agent_monitor, now);
        let tool_started = source.and_then(|(live, _)| app.monitoring.mission.tool_started(live));
        let activity = app.monitoring.jobs_ui.work_driver.as_ref();
        let history = super::jobs_glue::command_history(app);
        let active_work_driver = activity.filter(|activity| {
            activity.is_active()
                && !source.is_some_and(|(_, pinned)| pinned)
                && app.monitoring.mission.live_detail_agent().is_none()
        });
        let live = match active_work_driver {
            Some(activity) => live_window::work_driver_view(activity, history, app.theme),
            None => live_window::view(
                source,
                tool_started,
                &app.monitoring.recency,
                width,
                app.theme,
                now,
            ),
        };
        let mut finished = projection::terminal_aggregate(
            &app.monitoring.agent_monitor,
            app.monitoring.agent_monitor.jobs(),
        );
        // PL-97 M3: die Fehlschlag-Bursts des Reducers speisen das NEW-Abzeichen.
        finished_window::apply_failure_bursts(
            &mut finished,
            &app.conversation
                .activity
                .failure_badges(&app.monitoring.agent_monitor),
        );
        Self {
            source,
            tool_started,
            live,
            finished,
            work_driver: activity.map(|activity| {
                let mut line = super::jobs_glue::work_driver_line(activity);
                if let Some(history) = history {
                    line.push_str(" · ");
                    line.push_str(history);
                }
                line
            }),
            work_driver_body: active_work_driver.is_some(),
            now,
        }
    }

    fn render_work_driver(
        &self,
        app: &ChatApp,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
    ) -> bool {
        if !self.work_driver_body {
            return false;
        }
        let body_rows = area.height.saturating_sub(2);
        let mut limited;
        let view = if body_rows < self.live.body_lines_wanted() {
            limited = self.live.clone();
            limited.limit_body_rows(body_rows);
            &limited
        } else {
            &self.live
        };
        live_window::render_window(
            view,
            area,
            buf,
            app.theme,
            &app.monitoring.mission.live_scroll,
            focused,
            None,
        );
        true
    }

    /// Geometry input: the reserved bottom rows plus what LIVE and
    /// Finished / Failed want (LIVE body lines only count where they decide,
    /// see [`revealed_presence`]).
    fn mission_rows(&self, app: &ChatApp, rows: BodyRows, live_body_lines: u16) -> MissionRows {
        MissionRows {
            status: rows.status_rows,
            composer: rows.input_height,
            live_body_lines,
            finished: finished_window::rows_wanted(
                &self.finished,
                app.monitoring.mission.finished_expanded,
            ),
            cell_aspect_permille: app.viewport.cell_aspect_permille.get(),
        }
    }
}

/// Lays out and draws the body (windows, queue block, explorer/workbench)
/// and records the mouse regions of this frame. An open Assistant pane is
/// drawn beside or instead of it.
pub(super) fn compose_body(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    queue_lines: Vec<Line<'static>>,
    rows: BodyRows,
) -> BodyAreas {
    let area = rows.body_area(frame);
    if !app.assistant.is_open() {
        app.assistant.clear_area();
        return compose_chat(frame, app, queue_lines, rows, area);
    }
    let modal = chat_modal_active(app);
    let toggle = assistant_pane::toggle_label(app);
    if let Some((chat, column)) = crate::panes::assistant_column(area) {
        let mut body = compose_chat(frame, app, queue_lines, rows, chat);
        // `status_rows`/`input_height` were measured for the full width.
        for part in [&mut body.status, &mut body.input] {
            part.x = area.x;
            part.width = area.width;
        }
        let mut regions = app.viewport.last_regions.get();
        if regions.dialog.is_some() {
            regions.dialog = Some(body.input);
            app.viewport.last_regions.set(regions);
        }
        let pane = Rect {
            height: body.status.y.saturating_sub(area.y),
            ..column
        };
        app.assistant.render(frame, pane, app.theme, modal, &toggle);
        if modal && app.assistant.is_focused() && !app.assistant.is_drawn() {
            draw_answer_row(frame, app, chat, &mut body, &toggle);
        }
        return body;
    }
    if app.assistant.is_focused() && !modal {
        // The pane replaces the chat with its windows; there is no dialog.
        let input_height = rows.input_height.min(area.height);
        let status_height = rows.status_rows.min(area.height - input_height);
        let pane = Rect {
            height: area.height - input_height - status_height,
            ..area
        };
        let status = Rect {
            y: pane.y.saturating_add(pane.height),
            height: status_height,
            ..area
        };
        let input = Rect {
            y: status.y.saturating_add(status_height),
            height: input_height,
            ..area
        };
        app.viewport
            .last_regions
            .set(scroll_routing::FrameRegions::default());
        app.assistant.render(frame, pane, app.theme, modal, &toggle);
        return BodyAreas {
            history: Rect::new(area.x, area.y, 0, 0),
            status,
            input,
            workbench_hint: "",
        };
    }
    app.assistant.clear_area();
    let mut body = compose_chat(frame, app, queue_lines, rows, area);
    if app.assistant.is_focused() {
        draw_answer_row(frame, app, area, &mut body, &toggle);
    } else {
        body.workbench_hint = tr(
            "commands.assistant.background",
            " · Assistant open · /assistant",
        );
    }
    body
}

/// Explains why a question of the session chat takes no key: without room
/// for both, the question is on screen while the hidden Assistant pane still
/// has the focus. The status line drops such a hint first on a narrow
/// terminal, so it gets the last row of the chat in `area`.
fn draw_answer_row(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    area: Rect,
    body: &mut BodyAreas,
    toggle: &str,
) {
    let row = if body.history.width > 0 && body.history.height > 0 {
        // The caller draws the history later; it must not cover the row.
        body.history.height -= 1;
        let mut regions = app.viewport.last_regions.get();
        if regions.plan.is_some() {
            regions.plan = Some(body.history);
            app.viewport.last_regions.set(regions);
        }
        Rect {
            y: body.history.y.saturating_add(body.history.height),
            height: 1,
            ..body.history
        }
    } else if area.y < body.status.y {
        // A maximized window covers the chat; its first row gives way.
        Rect { height: 1, ..area }
    } else {
        body.workbench_hint = tr(
            "commands.assistant.answer_hint",
            " · Press the Assistant key, then answer",
        );
        return;
    };
    let hint = tr_args(
        "commands.assistant.modal",
        "Session chat needs an answer · {key}",
        &[("key", toggle)],
    );
    frame.render_widget(Clear, row);
    frame.render_widget(
        Paragraph::new(fit_width(&hint, usize::from(row.width)))
            .style(Style::default().fg(style::warning_color(app.theme))),
        row,
    );
}

/// The session chat with its windows inside `area`.
fn compose_chat(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    queue_lines: Vec<Line<'static>>,
    rows: BodyRows,
    area: Rect,
) -> BodyAreas {
    // Klassifiziert die Terminalgröße einmal pro Bild über
    // `classify_mission` (jede Ausrichtung): Hochformat-Stapel,
    // dreispaltiges Querformat, flaches Querformat (breite Seitenspalte)
    // oder Zusammenfassungs-/Kompakt-Fallback. `status_rows` und
    // `input_height` sind exakt die Zeilen, die Statuszeile bzw. Composer
    // reservieren.
    let content = MissionContent::new(app, area.width, Instant::now());
    let areas = crate::panes::classify_mission(
        area,
        &app.monitoring.panels,
        content.mission_rows(app, rows, content.live.body_lines_wanted()),
    );
    let windows_shown = app.monitoring.panels.agents_visible && !app.monitoring.panels.maximized;
    match areas.placement {
        MissionPlacement::PortraitStack if windows_shown => {
            compose_portrait(frame, app, queue_lines, rows, &areas, &content)
        }
        MissionPlacement::LandscapeThreeColumns | MissionPlacement::ShallowLandscape
            if !app.monitoring.panels.maximized =>
        {
            compose_columns(frame, app, queue_lines, rows, area, &areas, &content)
        }
        MissionPlacement::PortraitStack
        | MissionPlacement::LandscapeThreeColumns
        | MissionPlacement::ShallowLandscape
        | MissionPlacement::CompactSummary => {
            // Ausgeblendete (F3) oder maximierte Fenster: merken, was die
            // Fenster-Lage nach dem Einblenden zeigt (`Alt+J`/`Alt+F`/`Alt+L`).
            let revealed = if areas.placement == MissionPlacement::CompactSummary {
                MissionPresence::default()
            } else {
                revealed_presence(app, area, rows, &content)
            };
            compose_side_or_summary(frame, app, queue_lines, rows, area, revealed, &content)
        }
    }
}

/// Mission Control windows once `F3`/`F11` show them again (PL-97 C2/C3):
/// the same geometry with the windows visible, the LIVE body left out (it
/// never decides whether the card row or the Finished strip fit). LIVE is a
/// focus target only as the landscape window.
fn revealed_presence(
    app: &ChatApp,
    area: Rect,
    rows: BodyRows,
    content: &MissionContent<'_>,
) -> MissionPresence {
    let panels = PanelState {
        agents_visible: true,
        maximized: false,
        ..app.monitoring.panels.clone()
    };
    let areas = crate::panes::classify_mission(area, &panels, content.mission_rows(app, rows, 0));
    MissionPresence {
        jobs: areas.jobs.is_some(),
        finished: areas.finished.is_some(),
        live: areas.placement == MissionPlacement::LandscapeThreeColumns && areas.live.is_some(),
        agents_hidden: areas.agents.is_none(),
    }
}

/// Status hint when the workbench is on but `drawn` says it got no area.
fn workbench_hint(app: &ChatApp, drawn: bool) -> &'static str {
    if app.monitoring.panels.workbench_visible && !drawn {
        tr("chrome.workbench_hidden", WORKBENCH_HIDDEN_HINT)
    } else {
        ""
    }
}

/// Splits the queue block off the bottom of `chat` (the chat keeps
/// `history_min` rows), draws it and returns the history area above it.
fn split_queue(
    frame: &mut Frame<'_>,
    chat: Rect,
    queue_lines: Vec<Line<'static>>,
    history_min: u16,
    theme: Theme,
) -> Rect {
    // Warteschlange zwischen Chat und Statuszeile; der Chat behält
    // `history_min` Zeilen.
    let queue_height = u16::try_from(queue_lines.len())
        .unwrap_or(u16::MAX)
        .min(chat.height.saturating_sub(history_min));
    let history = Rect {
        height: chat.height.saturating_sub(queue_height),
        ..chat
    };
    if queue_height > 0 {
        let queue_area = Rect {
            y: history.y.saturating_add(history.height),
            height: queue_height,
            ..chat
        };
        frame.render_widget(
            Paragraph::new(queue_lines).style(Style::default().fg(style::border_color(theme))),
            queue_area,
        );
    }
    history
}

/// Draws the Active Agents and Active Jobs windows -- or an open detail view
/// over both of them -- and returns their mouse regions `(agents, jobs)`.
/// `finished_drawn`: a Finished / Failed window is in the same frame, so the
/// Agents window lists active runs only (PL-97 C4).
fn draw_cards(
    app: &ChatApp,
    agents: Option<Rect>,
    jobs: Option<Rect>,
    finished_drawn: bool,
    buf: &mut Buffer,
    theme: Theme,
) -> (Option<Rect>, Option<Rect>) {
    let focus = app.monitoring.panels.focus;
    match (app.monitoring.agent_detail.as_ref(), agents) {
        // Detailansicht ohne Vollbild (F11 in der Detailansicht): sie
        // ersetzt Agenten- und Jobs-Fenster; das Rad über ihr gehört ganz
        // der Detailansicht.
        (Some(detail), Some(agents)) => {
            let cards = jobs.map_or(agents, |jobs| agents.union(jobs));
            if detail.job.is_some() {
                crate::jobs_panel::render_job_detail(
                    detail.job_view.as_ref(),
                    cards,
                    buf,
                    &detail.scroll,
                    theme,
                );
            } else {
                app.monitoring.agent_monitor.render_agent_detail(
                    &detail.agent,
                    cards,
                    buf,
                    &detail.scroll,
                    detail.show_reasoning,
                );
            }
            (Some(cards), None)
        }
        (None, Some(agents)) => {
            let agents_area = if jobs.is_some() {
                AgentsArea::AgentsOnly(agents)
            } else {
                AgentsArea::Combined(agents)
            };
            agents_window::render(
                &app.monitoring.agent_monitor,
                agents_area,
                crate::agent_monitor::PanelScope::for_cards(finished_drawn),
                buf,
                theme,
                focus == PaneFocus::Agents,
            );
            // Durable samples own no hit targets and never enter the
            // process-job selection or the stop command.
            let jobs = jobs.map(|mut area| {
                for sample in super::jobs_glue::plan_jobs::lines(app) {
                    if area.height <= 3 {
                        break;
                    }
                    let line = crate::status_line::fit_width(sample, usize::from(area.width));
                    ratatui::widgets::Widget::render(
                        Paragraph::new(line).style(style::dim_style(theme)),
                        Rect { height: 1, ..area }, buf,
                    );
                    area.y = area.y.saturating_add(1);
                    area.height -= 1;
                }
                area
            });
            if let Some(jobs_area) = jobs {
                jobs_window::render(
                    app.monitoring.agent_monitor.jobs(),
                    &app.monitoring
                        .dod_mark
                        .job_badges(app.monitoring.agent_monitor.jobs()),
                    jobs_area,
                    buf,
                    theme,
                    &app.monitoring.mission.jobs,
                    focus == PaneFocus::Jobs,
                );
            }
            (Some(agents), jobs)
        }
        (_, None) => (None, None),
    }
}

/// Portrait stack (PL-97 C2, W02): Active Agents | Active Jobs (two windows,
/// never combined), the bordered Reasoning window (mixed stream of all
/// agents, focusable and scrollable like the landscape LIVE window), the
/// Finished / Failed strip below it and the chat over the full width. Modal
/// dialogs and approval questions are drawn later into the status/composer
/// areas, so they always lie over (after) the windows, never inside them.
fn compose_portrait(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    queue_lines: Vec<Line<'static>>,
    rows: BodyRows,
    areas: &MissionAreas,
    content: &MissionContent<'_>,
) -> BodyAreas {
    let theme = app.theme;
    let history = split_queue(frame, areas.chat, queue_lines, rows.history_min, theme);

    let focus = app.monitoring.panels.focus;
    let (agents_region, jobs_region) = draw_cards(
        app,
        areas.agents,
        areas.jobs,
        areas.finished.is_some(),
        frame.buffer_mut(),
        theme,
    );
    if let Some(live_area) = areas.live
        && !content.render_work_driver(app, live_area, frame.buffer_mut(), focus == PaneFocus::Live)
    {
        render_reasoning_window(
            frame,
            app,
            live_area,
            focus == PaneFocus::Live,
            content.work_driver.as_deref(),
        );
    }
    let buf = frame.buffer_mut();
    if let Some(finished_area) = areas.finished {
        finished_window::render(
            &content.finished,
            finished_area,
            buf,
            theme,
            &app.monitoring.mission.finished,
            focus == PaneFocus::Finished,
            app.monitoring.dod_mark.visible(),
        );
    }
    if let Some(explorer_area) = areas.explorer {
        render_explorer_panel(app, explorer_area, buf, theme);
    }
    if let Some(workbench_area) = areas.workbench {
        app.monitoring
            .workbench
            .render(workbench_area, buf, theme, focus == PaneFocus::Workbench);
    }

    let presence = MissionPresence {
        jobs: jobs_region.is_some(),
        finished: areas.finished.is_some(),
        // Das Reasoning-Fenster des Hochformats ist fokussier- und
        // scrollbar; die Detailansicht (`Alt+L`) öffnet dort maximiert.
        live: areas.live.is_some(),
        agents_hidden: areas.agents.is_none(),
    };
    app.viewport.last_regions.set(scroll_routing::FrameRegions {
        agents: agents_region,
        jobs: jobs_region,
        finished: areas.finished,
        live: areas.live,
        dialog: rows.dialog_open.then_some(areas.composer),
        plan: app.session_ui.plan_ui.covers_history().then_some(history),
        presence,
        // Sichtbar: nach dem Einblenden gilt dieselbe Lage (ohne die
        // Detailansicht, die beim Schließen das Jobs-Fenster freigibt).
        // LIVE gilt dort nur im dreispaltigen Querformat (Detail an Ort und
        // Stelle); im Hochformat öffnet `Alt+L` die maximierte Detailansicht.
        revealed: MissionPresence {
            jobs: areas.jobs.is_some(),
            live: false,
            ..presence
        },
    });
    BodyAreas {
        history,
        status: areas.status,
        input: areas.composer,
        workbench_hint: workbench_hint(app, areas.workbench.is_some()),
    }
}

/// Three-column landscape and shallow landscape (PL-97 C3).
///
/// Three columns: five separately bordered windows at the PL-94 anchors
/// (chat left and widest; Finished / Failed top-centre, LIVE below it;
/// Active Agents above Active Jobs far right), the explorer left of the chat
/// and the workbench below the jobs when the geometry places them. LIVE is
/// a focusable window there; with its detail open (`Alt+L`) it shows the
/// existing agent detail of the LIVE source in the same rect.
///
/// Shallow: today's side column with agents stacked above jobs, a one-row
/// Finished strip and a header-only LIVE strip above the (unframed) chat.
fn compose_columns(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    queue_lines: Vec<Line<'static>>,
    rows: BodyRows,
    area: Rect,
    areas: &MissionAreas,
    content: &MissionContent<'_>,
) -> BodyAreas {
    let theme = app.theme;
    let focus = app.monitoring.panels.focus;
    let three_columns = areas.placement == MissionPlacement::LandscapeThreeColumns;
    // Im dreispaltigen Querformat ist der Chat ein eigenes gerahmtes
    // Fenster; im flachen Querformat bleibt er wie bisher ohne Rahmen.
    let chat = if three_columns {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(window_border(theme, focus == PaneFocus::Chat))
            .title(fit_width(
                tr("chrome.chat_title", CHAT_TITLE),
                usize::from(areas.chat.width.saturating_sub(2)),
            ));
        let inner = block.inner(areas.chat);
        frame.render_widget(block, areas.chat);
        inner
    } else {
        areas.chat
    };
    let history = split_queue(frame, chat, queue_lines, rows.history_min, theme);

    let buf = frame.buffer_mut();
    let (agents_region, jobs_region) = draw_cards(
        app,
        areas.agents,
        areas.jobs,
        areas.finished.is_some(),
        buf,
        theme,
    );
    if let Some(finished_area) = areas.finished {
        if three_columns {
            render_finished_framed(
                &content.finished,
                finished_area,
                buf,
                theme,
                &app.monitoring.mission.finished,
                focus == PaneFocus::Finished,
                app.monitoring.dod_mark.visible(),
            );
        } else {
            finished_window::render(
                &content.finished,
                finished_area,
                buf,
                theme,
                &app.monitoring.mission.finished,
                focus == PaneFocus::Finished,
                app.monitoring.dod_mark.visible(),
            );
        }
    }
    if let Some(live_area) = areas.live {
        if three_columns {
            render_live_window(app, content, live_area, buf, focus == PaneFocus::Live);
        } else if let Some(activity) = content.work_driver.as_deref() {
            let title = tr("mission.live", live_window::LIVE_TITLE);
            live_window::render_activity_row(
                &format!("{title} · {activity}"),
                live_area,
                buf,
                theme,
            );
        } else {
            // Der Kopfzeilen-Streifen ist nur so breit wie die Chat-Spalte.
            let strip = live_window::view(
                content.source,
                content.tool_started,
                &app.monitoring.recency,
                live_area.width,
                theme,
                content.now,
            );
            live_window::render(&strip, live_area, buf, theme);
        }
    }
    if let Some(explorer_area) = areas.explorer {
        render_explorer_panel(app, explorer_area, buf, theme);
    }
    if let Some(workbench_area) = areas.workbench {
        app.monitoring
            .workbench
            .render(workbench_area, buf, theme, focus == PaneFocus::Workbench);
    }

    let (presence, revealed) = if app.monitoring.panels.agents_visible {
        let presence = MissionPresence {
            jobs: jobs_region.is_some(),
            finished: areas.finished.is_some(),
            // Nur das gerahmte LIVE-Fenster der Mittelspalte ist ein
            // Fokusziel; der Kopfzeilen-Streifen des flachen Querformats
            // nicht.
            live: three_columns && areas.live.is_some(),
            agents_hidden: areas.agents.is_none(),
        };
        (
            presence,
            MissionPresence {
                jobs: areas.jobs.is_some(),
                ..presence
            },
        )
    } else {
        (
            MissionPresence::default(),
            revealed_presence(app, area, rows, content),
        )
    };
    app.viewport.last_regions.set(scroll_routing::FrameRegions {
        agents: agents_region,
        jobs: jobs_region,
        finished: areas.finished,
        live: areas.live,
        dialog: rows.dialog_open.then_some(areas.composer),
        plan: app.session_ui.plan_ui.covers_history().then_some(history),
        presence,
        revealed,
    });
    BodyAreas {
        history,
        status: areas.status,
        input: areas.composer,
        workbench_hint: workbench_hint(app, areas.workbench.is_some()),
    }
}

/// Border style of a window: accent while focused.
pub(super) fn window_border(theme: Theme, focused: bool) -> Style {
    if focused {
        Style::default().fg(style::accent_color(theme))
    } else {
        Style::default().fg(style::border_color(theme))
    }
}

/// Bordered Finished / Failed window of the three-column landscape: the
/// frame first, then [`finished_window::render`] inside it with its header
/// rule (`─ FINISHED / FAILED · ✓ n · ✗ n ───`) on the top border row
/// between the corners. The window title is therefore exactly the
/// renderer's own header -- the same totals (without the pending-link row)
/// and anything later added to it -- instead of a second derivation.
fn render_finished_framed(
    rows: &[TerminalRow],
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ui: &WindowUi,
    focused: bool,
    dod: Option<crate::dod_view::DodMark>,
) {
    let area = area.intersection(buf.area);
    if area.width < 3 || area.height < 3 {
        return;
    }
    // Erst der Rahmen, dann der Inhalt: seine Kopfzeile ersetzt die obere
    // Rahmenzeile zwischen den Ecken und ist damit der Fenstertitel.
    Block::default()
        .borders(Borders::ALL)
        .border_style(window_border(theme, focused))
        .render(area, buf);
    let content = Rect {
        x: area.x.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(1),
        ..area
    };
    finished_window::render(rows, content, buf, theme, ui, focused, dod);
}

/// Finished / Failed totals `(ok, failed)` of the compact counters: like the
/// window header, the pending-link row `Agent child (pending)` never counts
/// (plan §3.3.3; it belongs to its run once that is known).
fn counted_totals(rows: &[TerminalRow]) -> (usize, usize) {
    rows.iter()
        .filter(|row| row.category.is_counted())
        .fold((0, 0), |(ok, failed), row| {
            (ok + row.ok, failed + row.failed)
        })
}

/// LIVE in the landscape centre column: the bordered, scrollable LIVE
/// window, or -- with its detail open (`Alt+L`) -- the existing agent detail
/// of the LIVE source in the same rect.
fn render_live_window(
    app: &ChatApp,
    content: &MissionContent<'_>,
    area: Rect,
    buf: &mut Buffer,
    focused: bool,
) {
    if let Some(agent) = app.monitoring.mission.live_detail_agent() {
        // Keep the WorkDriver footer when the pane shows an agent's detail.
        // Leave enough height for the detail border and one content line.
        let activity = content.work_driver.as_deref().filter(|_| area.height > 3);
        let area = live_window::reserve_activity_row(area, activity, buf, app.theme);
        app.monitoring.agent_monitor.render_agent_detail(
            &harw_types::SessionId(agent.to_owned()),
            area,
            buf,
            &app.monitoring.mission.live_scroll,
            app.monitoring.mission.live_detail_reasoning,
        );
        return;
    }
    if content.render_work_driver(app, area, buf, focused) {
        return;
    }
    // Die Zeilen für die Innenbreite des Fensters aufbereiten (der Rahmen
    // ersetzt den Einzug der Streifen).
    let width = area
        .width
        .saturating_sub(2)
        .saturating_add(live_window::LIVE_INDENT);
    let view = live_window::view(
        content.source,
        content.tool_started,
        &app.monitoring.recency,
        width,
        app.theme,
        content.now,
    );
    live_window::render_window(
        &view,
        area,
        buf,
        app.theme,
        &app.monitoring.mission.live_scroll,
        focused,
        content.work_driver.as_deref(),
    );
}

/// The portrait Reasoning window: the bordered, scrollable mixed stream of
/// all agents (or only the agent pinned with `p`), scrolled by
/// [`crate::mission::MissionUi::live_scroll`] like the landscape LIVE window.
fn render_reasoning_window(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    area: Rect,
    focused: bool,
    work_driver: Option<&str>,
) {
    let area = area.intersection(frame.area());
    let pinned = app.monitoring.mission.pinned_agent.as_deref();
    let inner_width = area.width.saturating_sub(2);
    let viewport = usize::from(
        area.height
            .saturating_sub(2 + u16::from(work_driver.is_some())),
    );
    // Wie der Chat-Verlauf: umbrochene Zeilen zählen, der Versatz zählt vom
    // Ende (0 folgt der neuesten Zeile). `scroll_total` ist monoton (Zeilen
    // plus verdrängte Zeilen), damit eine hochgescrollte Ansicht stabil
    // bleibt, wenn der Ring alte Zeilen verwirft; der Zähler ist im Feed
    // zwischengespeichert, hier wird nicht neu umbrochen. Der gespeicherte
    // Versatz wird auf die Zeilen gekappt, die der Ring noch hält, damit der
    // Nutzer nicht in verworfene Zeilen scrollen kann.
    let total = app
        .conversation
        .reasoning_feed
        .scroll_total(inner_width, pinned);
    app.monitoring
        .mission
        .live_scroll
        .sync_layout(total, viewport, inner_width);
    let max_offset = app
        .conversation
        .reasoning_feed
        .line_count(inner_width, pinned)
        .saturating_sub(viewport);
    let scroll_from_bottom = app.monitoring.mission.live_scroll.cap_offset(max_offset);
    crate::mission::reasoning_feed::render(
        frame,
        area,
        &app.conversation.reasoning_feed,
        scroll_from_bottom,
        focused,
        pinned,
        app.theme,
        work_driver,
    );
}

/// One-line summary of the compact placement (PL-97 C3): the three window
/// identities as counters `Agents n · Jobs n · Done ok/✗failed`, then
/// today's agents summary. `None` while there is nothing to count (no
/// child agent and no job), so the line costs nothing.
fn compact_summary_line(
    app: &ChatApp,
    finished: &[TerminalRow],
    width: u16,
    focused: bool,
) -> Option<Line<'static>> {
    let theme = app.theme;
    let monitor = &app.monitoring.agent_monitor;
    let jobs = monitor.jobs();
    // Die heutige Zusammenfassung ohne eigene Fokusmarke (die steht vorn).
    let legacy = crate::agent_monitor::render_collapsed_summary(monitor, width, theme, false);
    if legacy.is_none() && jobs.is_empty() {
        return None;
    }
    // PL-97 C4: ein vom Agentenlauf vertretener Kind-Job zählt als Agent.
    let running = crate::mission::projection::running_job_count(jobs);
    let (ok, failed) = counted_totals(finished);
    let marker = if focused { "▸ " } else { "" };
    let failed_style = if failed > 0 {
        style::error_style(theme)
    } else {
        style::dim_style(theme)
    };
    let mut spans = vec![
        Span::styled(
            tr_args(
                "chrome.mission_counts",
                "{marker}Agents {agents} · Jobs {jobs} · Done {done}/",
                &[
                    ("marker", marker),
                    ("agents", &monitor.active_count().to_string()),
                    ("jobs", &running.to_string()),
                    ("done", &ok.to_string()),
                ],
            ),
            Style::default().fg(style::accent_color(theme)),
        ),
        Span::styled(format!("✗{failed}"), failed_style),
    ];
    if let Some(legacy) = legacy {
        spans.push(Span::styled(" │ ", style::dim_style(theme)));
        spans.extend(legacy.spans);
    }
    Some(Line::from(spans))
}

/// Wide side column (agents/workbench right, explorer left) of a maximized
/// panel or, on narrow terminals, the one-line agents summary above the
/// status line -- the pre-C2 composition; the summary line leads with the
/// Mission Control counters (C3).
fn compose_side_or_summary(
    frame: &mut Frame<'_>,
    app: &ChatApp,
    queue_lines: Vec<Line<'static>>,
    rows: BodyRows,
    area: Rect,
    revealed: MissionPresence,
    content: &MissionContent<'_>,
) -> BodyAreas {
    let theme = app.theme;
    let BodyRows {
        status_rows,
        input_height,
        history_min,
        dialog_open,
        ..
    } = rows;
    // Schmale Terminals: das Agenten-Panel klappt zu einer Zeile über der
    // Statuszeile zusammen (ab `AGENTS_SUMMARY_MIN_HEIGHT` Zeilen, darunter
    // entfällt es ganz), damit der Chat seine Breite behält.
    let agents_collapsed = app.monitoring.panels.agents_visible
        && !app.monitoring.panels.maximized
        && area.width < crate::panes::AGENTS_PANEL_MIN_TERMINAL_WIDTH;
    let agents_summary = if area.height >= crate::panes::AGENTS_SUMMARY_MIN_HEIGHT
        && area.height > input_height + history_min + 2
    {
        let mut line = if agents_collapsed {
            compact_summary_line(
                app,
                &content.finished,
                area.width,
                app.monitoring.panels.focus == PaneFocus::Agents,
            )
        } else {
            None
        };
        if app.monitoring.panels.agents_visible
            && !app.monitoring.panels.maximized
            && let Some(activity) = content.work_driver.as_deref()
        {
            let mut summary = Line::styled(
                fit_width(activity, usize::from(area.width)),
                style::dim_style(theme),
            );
            if let Some(counters) = line {
                summary.spans.push(Span::raw(" · "));
                summary.spans.extend(counters.spans);
            }
            line = Some(summary);
        }
        line
    } else {
        None
    };
    let summary_height = u16::from(agents_summary.is_some());

    // Der Block darf den Verlauf nie ganz verdrängen.
    let queue_height = u16::try_from(queue_lines.len()).unwrap_or(u16::MAX).min(
        area.height
            .saturating_sub(input_height + summary_height + 4),
    );

    // History | Warteschlange | permanente Statuszeile | Eingabe. Der
    // Sicherheitsmodus muss sichtbar bleiben und darf nicht vom Verlauf
    // verdrängt werden.
    let [body_area, queue_area, summary_area, status_area, input_area] = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(history_min),
            Constraint::Length(queue_height),
            Constraint::Length(summary_height),
            Constraint::Length(status_rows),
            Constraint::Length(input_height),
        ])
        .areas(area);
    if let Some(summary) = agents_summary {
        frame.render_widget(Paragraph::new(summary), summary_area);
    }
    if queue_height > 0 {
        frame.render_widget(
            Paragraph::new(queue_lines).style(Style::default().fg(style::border_color(theme))),
            queue_area,
        );
    }
    // Seitenpanels (Explorer links, Agenten rechts) teilen sich die obere
    // Fläche mit dem Verlauf; auf schmalen Terminals bleibt nur der Chat.
    let pane_areas = crate::panes::split(body_area, &app.monitoring.panels);
    let history_area = pane_areas
        .chat
        .unwrap_or(Rect::new(body_area.x, body_area.y, 0, 0));
    app.viewport.last_regions.set(scroll_routing::FrameRegions {
        agents: pane_areas.agents,
        dialog: dialog_open.then_some(input_area),
        plan: app
            .session_ui
            .plan_ui
            .covers_history()
            .then_some(history_area),
        revealed,
        ..scroll_routing::FrameRegions::default()
    });
    if let Some(agents_area) = pane_areas.agents {
        if let Some(detail) = app.monitoring.agent_detail.as_ref() {
            if detail.job.is_some() {
                // Plan R9, Teil F: Job-Detailansicht (Kopf und Log-Ende).
                crate::jobs_panel::render_job_detail(
                    detail.job_view.as_ref(),
                    agents_area,
                    frame.buffer_mut(),
                    &detail.scroll,
                    theme,
                );
            } else {
                app.monitoring.agent_monitor.render_agent_detail(
                    &detail.agent,
                    agents_area,
                    frame.buffer_mut(),
                    &detail.scroll,
                    detail.show_reasoning,
                );
            }
        } else {
            crate::agent_monitor::render_agents_panel(
                &app.monitoring.agent_monitor,
                agents_area,
                frame.buffer_mut(),
                theme,
                app.monitoring.panels.focus == PaneFocus::Agents,
            );
        }
    }
    if let Some(explorer_area) = pane_areas.explorer {
        render_explorer_panel(app, explorer_area, frame.buffer_mut(), theme);
    }
    if let Some(workbench_area) = pane_areas.workbench {
        app.monitoring.workbench.render(
            workbench_area,
            frame.buffer_mut(),
            theme,
            app.monitoring.panels.focus == PaneFocus::Workbench,
        );
    }
    // Vollbild eines anderen Panels blendet die Werkbank absichtlich aus.
    let workbench_drawn = pane_areas.workbench.is_some() || app.monitoring.panels.maximized;
    BodyAreas {
        history: history_area,
        status: status_area,
        input: input_area,
        workbench_hint: workbench_hint(app, workbench_drawn),
    }
}
