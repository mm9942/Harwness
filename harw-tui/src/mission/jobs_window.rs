//! Active Jobs window (PL-97 C2/C4).
//!
//! Its own bordered window next to Active Agents (portrait stack from
//! `PHONE_DOCK_SPLIT_MIN_COLS` columns) with its own selection and scroll
//! ([`WindowUi`]). Rows come from [`display_rows`] and are drawn with the
//! same single-line renderer as the legacy jobs group
//! ([`crate::jobs_panel::job_line`]): never wrapped, clipped with `…`. The
//! selection is anchored by job id ([`row_keys`]), so it stays on the same
//! job when a running job finishes and remains in the recent completions.
//! Older completions move out of this window into the grouped history; the
//! job manager snapshot, underlying records and audit trail are not changed.
//!
//! # Scope: managed jobs only
//! The window lists the session's **managed** jobs (`JobManager`, the
//! `/jobs` operation) and nothing else. Durable `harw-job-store` work items
//! are out of this window (PL-97 §8.3): they have their own lease/claim
//! path (`/jobs work`, `JobMutationScope`), which a key here must never
//! bypass. A job-backed child agent appears as its agent run, not a second
//! time as a job, while job and run agree; a job that ended while its run
//! still shows as active keeps its row ([`crate::jobs_panel::JobRow::is_listed`]).
//!
//! # Keys (focused)
//! `↑`/`↓`, `k`/`j` select (`k` stays "up", as in every list), PgUp/PgDn,
//! Home/End, `h` toggles recent completions, `c` hides them again,
//! `Enter` opens the job detail, `x` asks to stop the selected
//! running job ([`super::stop_job`]: confirmation, then the literal line
//! `/jobs stop <id>` through the regular command path).
//!
//! # DoD badge (PL-97 E4)
//! A row whose own job cgroup has correlated high/critical Harw-DoD findings
//! shows `⛨ n`. The counts come from the `/dod status` read the status-line
//! mark already makes (no timer and no file read of its own); the badge is
//! hidden for `n = 0` and whenever DoD is unavailable.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{
    Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget,
    Widget,
};

use super::WindowUi;
use super::projection::{attention_rows, job_window_rows, requires_attention, running_job_count};
use crate::jobs_panel::JobRow;
use crate::status_line::fit_width;
use crate::style::{self, Theme};

fn display_rows<'a>(jobs: &'a [JobRow], ui: &WindowUi) -> Vec<&'a JobRow> {
    if ui.job_history_expanded() {
        job_window_rows(jobs)
    } else {
        attention_rows(jobs)
    }
}

/// Draws the Active Jobs window into `area` (bordered, title with the number
/// of running jobs). `badges` are the `(job id, n)` pairs of the DoD job
/// correlation ([`crate::dod_view::DodMarkFeed::job_badges`], PL-97 E4): a
/// row with `n > 0` correlated high/critical findings shows `⛨ n`.
pub(crate) fn render(
    jobs: &[JobRow],
    badges: &[(String, u32)],
    area: Rect,
    buf: &mut Buffer,
    theme: Theme,
    ui: &WindowUi,
    focused: bool,
) {
    let area = area.intersection(buf.area);
    if area.width < 3 || area.height < 3 {
        return;
    }
    let rows = display_rows(jobs, ui);
    let running = running_job_count(jobs);
    let inner_width = usize::from(area.width.saturating_sub(2));
    let mut title = crate::i18n::tr_args(
        "mission.jobs_title",
        " Jobs · {running} active ",
        &[("running", &running.to_string())],
    );
    let historical = jobs
        .iter()
        .filter(|row| row.is_listed() && !requires_attention(row))
        .count();
    if historical > 0 || ui.job_history_expanded() {
        let history_marker = if ui.job_history_expanded() {
            '−'
        } else {
            '+'
        };
        title.push_str(&format!("· {history_marker}{historical} [h] "));
    }
    let title = fit_width(&title, inner_width);
    let border = if focused {
        Style::default().fg(style::accent_color(theme))
    } else {
        Style::default().fg(style::border_color(theme))
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border)
        .title(title);
    let inner = block.inner(area);
    block.render(area, buf);

    let height = usize::from(inner.height);
    let keys: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    if rows.is_empty() {
        ui.window_start(&keys, height);
        let empty = if historical > 0 {
            crate::i18n::tr("mission.no_active_jobs", "No active jobs.")
        } else {
            crate::i18n::tr("mission.no_jobs", "No jobs.")
        };
        Paragraph::new(Line::styled(
            fit_width(empty, inner_width),
            style::dim_style(theme),
        ))
        .render(inner, buf);
        return;
    }
    let selected = ui.selected(&keys);
    let offset = ui.window_start(&keys, height);
    let visible: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(height)
        .map(|(index, row)| {
            let badge = badges
                .iter()
                .find(|(id, _)| *id == row.id)
                .map(|(_, count)| *count);
            crate::jobs_panel::job_line_with_badge(
                row,
                focused && index == selected,
                inner_width,
                theme,
                badge,
            )
        })
        .collect();
    Paragraph::new(visible).render(inner, buf);

    let max_offset = rows.len().saturating_sub(height);
    if max_offset > 0 {
        let bar_area = Rect {
            width: inner.width.saturating_add(1),
            ..inner
        }
        .intersection(area);
        let mut state = ScrollbarState::new(max_offset.saturating_add(1))
            .position(offset)
            .viewport_content_length(height);
        StatefulWidget::render(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None),
            bar_area,
            buf,
            &mut state,
        );
    }
}

/// Row keys (job ids) in display order: the selection anchor of the window.
#[must_use]
pub(crate) fn row_keys<'a>(jobs: &'a [JobRow], ui: &WindowUi) -> Vec<&'a str> {
    display_rows(jobs, ui)
        .into_iter()
        .map(|row| row.id.as_str())
        .collect()
}

/// Id of the selected job, if any.
#[must_use]
pub(crate) fn selected_job(jobs: &[JobRow], ui: &WindowUi) -> Option<String> {
    selected_row(jobs, ui).map(|row| row.id.clone())
}

/// The selected job row, if any.
#[must_use]
pub(crate) fn selected_row<'a>(jobs: &'a [JobRow], ui: &WindowUi) -> Option<&'a JobRow> {
    let rows = display_rows(jobs, ui);
    let keys: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    rows.get(ui.selected(&keys)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs_panel::ChildRunLink;
    use crate::mission::projection::{older_job_count, tests::job};
    use crate::test_support::{TestError, TestResult, ctx};

    fn screen(jobs: &[JobRow], ui: &WindowUi, focused: bool) -> TestResult<Vec<String>> {
        screen_with(jobs, &[], ui, focused)
    }

    fn screen_with(
        jobs: &[JobRow],
        badges: &[(String, u32)],
        ui: &WindowUi,
        focused: bool,
    ) -> TestResult<Vec<String>> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(34, 4))
            .map_err(ctx("test terminal"))?;
        terminal
            .draw(|frame| {
                let area = frame.area();
                render(
                    jobs,
                    badges,
                    area,
                    frame.buffer_mut(),
                    Theme::Dark,
                    ui,
                    focused,
                );
            })
            .map_err(ctx("draw"))?;
        let buffer = terminal.backend().buffer();
        Ok((0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect())
    }

    #[test]
    fn jobs_window_has_its_own_selection_and_scroll() -> TestResult {
        let jobs = vec![
            job("j1", true, false, "läuft"),
            job("j2", true, false, "läuft"),
            job("j3", false, true, "fehlgeschlagen"),
        ];
        let row = |rows: &[String], index: usize| -> TestResult<String> {
            rows.get(index).cloned().ok_or(TestError::Missing("row"))
        };
        let mut ui = WindowUi::default();
        let rows = screen(&jobs, &ui, true)?;
        assert!(row(&rows, 0)?.contains("Jobs · 2 active"), "{rows:?}");
        let first = row(&rows, 1)?;
        assert!(first.contains("▸") && first.contains("name-j1"), "{rows:?}");
        assert!(row(&rows, 2)?.contains("name-j2"), "{rows:?}");

        ui.toggle_job_history();
        let keys = row_keys(&jobs, &ui);
        ui.select_edge(true, &keys);
        let rows = screen(&jobs, &ui, true)?;
        let last = row(&rows, 2)?;
        assert!(
            last.contains("▸") && last.contains("name-j3"),
            "the selection is followed: {rows:?}"
        );
        assert_eq!(ui.scroll_offset(), 1);
        assert_eq!(selected_job(&jobs, &ui).as_deref(), Some("j3"));

        let rows = screen(&jobs, &ui, false)?;
        assert!(
            !rows.iter().any(|row| row.contains("▸")),
            "no marker without focus: {rows:?}"
        );
        let empty = screen(&[], &WindowUi::default(), false)?;
        assert!(row(&empty, 1)?.contains("No jobs."), "{empty:?}");
        Ok(())
    }

    #[test]
    fn zero_active_jobs_show_only_the_history_count_until_expanded() -> TestResult {
        let jobs = vec![job("old", false, true, "failed")];
        let mut ui = WindowUi::default();
        assert!(row_keys(&jobs, &ui).is_empty());
        let view = screen(&jobs, &ui, true)?.join("\n");
        assert!(view.contains("+1") && !view.contains("name-old"), "{view}");
        ui.toggle_job_history();
        assert_eq!(row_keys(&jobs, &ui), ["old"]);
        ui.hide_job_history();
        assert!(row_keys(&jobs, &ui).is_empty());
        assert_eq!(jobs.len(), 1, "presentation did not delete the job");
        Ok(())
    }

    #[test]
    fn a_terminal_job_with_unresolved_child_link_remains_visible() {
        let mut pending = job("unresolved", false, true, "failed");
        pending.child_link = ChildRunLink::RunActive;
        let jobs = vec![job("old", false, true, "failed"), pending];
        let ui = WindowUi::default();
        assert_eq!(row_keys(&jobs, &ui), ["unresolved"]);
    }

    #[test]
    fn unresolved_rows_do_not_consume_recent_history_slots() -> TestResult {
        let mut pending = job("pending", false, true, "failed");
        pending.child_link = ChildRunLink::Pending;
        let mut linked = job("linked", false, true, "failed");
        linked.child_link = ChildRunLink::RunActive;
        let mut unresolved = job("held", false, true, "failed");
        unresolved.suspension_unresolved = true;
        // No timestamps: the final three snapshot entries used to fill the
        // entire history budget before the window removed duplicates.
        let jobs = vec![
            job("old", false, true, "failed"),
            job("a", false, true, "failed"),
            job("b", false, true, "failed"),
            job("c", false, true, "failed"),
            pending,
            linked,
            unresolved,
        ];
        let mut ui = WindowUi::default();
        let attention = ["pending", "linked", "held"];
        assert_eq!(row_keys(&jobs, &ui), attention);
        assert_eq!(older_job_count(&jobs), 1);
        ui.toggle_job_history();
        let keys = row_keys(&jobs, &ui);
        assert_eq!(keys, ["pending", "linked", "held", "c", "b", "a"]);
        ui.select_edge(true, &keys);
        assert_eq!(selected_job(&jobs, &ui).as_deref(), Some("a"));
        let view = screen(&jobs, &ui, true)?.join("\n");
        assert!(
            view.contains("name-a") && !view.contains("name-old"),
            "{view}"
        );
        ui.hide_job_history();
        assert_eq!(row_keys(&jobs, &ui), attention);
        assert_eq!(selected_job(&jobs, &ui).as_deref(), Some("held"));
        Ok(())
    }

    /// The selection is anchored by job id: when the job above it finishes
    /// and the rows reorder (running first, then finished), Enter still
    /// opens the job the operator picked.
    #[test]
    fn selection_stays_on_its_job_when_the_rows_reorder() -> TestResult {
        let mut jobs = vec![
            job("j1", true, false, "läuft"),
            job("j2", true, false, "läuft"),
            job("j3", true, false, "läuft"),
        ];
        let mut ui = WindowUi::default();
        ui.toggle_job_history();
        let keys = row_keys(&jobs, &ui);
        ui.select_step(true, &keys);
        assert_eq!(selected_job(&jobs, &ui).as_deref(), Some("j2"));
        let first = jobs.first_mut().ok_or(TestError::Missing("j1"))?;
        first.active = false;
        first.state = harw_tool_job::JobState::Succeeded;
        assert_eq!(row_keys(&jobs, &ui), vec!["j2", "j3", "j1"]);
        assert_eq!(selected_job(&jobs, &ui).as_deref(), Some("j2"));
        let rows = screen(&jobs, &ui, true)?;
        let marked = rows
            .iter()
            .find(|row| row.contains("▸"))
            .ok_or(TestError::Missing("selection marker"))?;
        assert!(marked.contains("name-j2"), "{rows:?}");
        jobs.retain(|row| row.id != "j2");
        assert_eq!(
            selected_job(&jobs, &ui).as_deref(),
            Some("j3"),
            "gone: the row that moved into its place is selected"
        );
        Ok(())
    }

    /// PL-97 E4: the `⛨ n` badge from a `/dod status` fixture: shown on the
    /// row whose own cgroup has correlated high/critical findings (never on
    /// `harw-job-…-e10` for `harw-job-…-e1`), hidden for rows without, for
    /// `n = 0`, for an unverified source and when DoD is unavailable.
    #[test]
    fn jobs_window_shows_the_dod_badge_from_the_status_read() -> TestResult {
        let mut own = job("j1", true, false, "läuft");
        own.cgroup = Some("/harw.slice/harw-job-j1-e1".to_owned());
        let mut sibling = job("j2", true, false, "läuft");
        sibling.cgroup = Some("/harw.slice/harw-job-j1-e10".to_owned());
        let unscoped = job("j3", true, false, "läuft");
        let jobs = vec![own, sibling, unscoped];

        let status = |verified: bool| {
            let mut status = crate::dod_view::tests::status_fixture(3, verified);
            if let Some(attention) = status.get_mut("attention").and_then(|a| a.as_object_mut()) {
                attention.insert(
                    "scopes".to_owned(),
                    serde_json::json!([
                        {"scope": "/sys/fs/cgroup/harw.slice/harw-job-j1-e1/sub", "count": 2},
                        {"scope": "/harw.slice/harw-job-j1-e1", "count": 1},
                        {"scope": "/system.slice/sshd.service", "count": 4},
                    ]),
                );
            }
            status
        };
        let output = |data: serde_json::Value| harw_operations::OpOutput {
            text: String::new(),
            data: Some(data),
        };
        // An unverified source (home/override export) plants no badge.
        let mut feed = crate::dod_view::DodMarkFeed::default();
        assert!(feed.apply(&Ok(output(status(false)))));
        assert!(feed.job_badges(&jobs).is_empty());

        let mut feed = crate::dod_view::DodMarkFeed::default();
        assert!(feed.apply(&Ok(output(status(true)))));
        let badges = feed.job_badges(&jobs);
        assert_eq!(badges, vec![("j1".to_owned(), 3)]);

        let tall = |badges: &[(String, u32)]| -> TestResult<Vec<String>> {
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 5))
                .map_err(ctx("test terminal"))?;
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render(
                        &jobs,
                        badges,
                        area,
                        frame.buffer_mut(),
                        Theme::Dark,
                        &WindowUi::default(),
                        false,
                    );
                })
                .map_err(ctx("draw"))?;
            let buffer = terminal.backend().buffer();
            Ok((0..buffer.area.height)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect())
        };
        let rows = tall(&badges)?;
        let line = |name: &str| -> TestResult<String> {
            rows.iter()
                .find(|row| row.contains(name))
                .cloned()
                .ok_or(TestError::Missing("job row"))
        };
        assert!(line("name-j1")?.contains("⛨ 3"), "{rows:?}");
        assert!(!line("name-j2")?.contains("⛨"), "{rows:?}");
        assert!(!line("name-j3")?.contains("⛨"), "{rows:?}");

        // n = 0 hides the badge.
        let zero = tall(&[("j1".to_owned(), 0)])?;
        assert!(!zero.iter().any(|row| row.contains("⛨")), "{zero:?}");

        // DoD unavailable (read failed): no badges at all.
        assert!(feed.apply(&Err("DoD nicht verfügbar".to_owned())));
        assert!(feed.job_badges(&jobs).is_empty());
        Ok(())
    }
}
