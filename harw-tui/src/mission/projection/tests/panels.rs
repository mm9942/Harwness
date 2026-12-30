//! Render both real Mission Control windows from one manager snapshot.
use super::*;
use crate::{
    mission::{WindowUi, finished_window, jobs_window},
    overlay_view::OverlayView as _,
    style::Theme,
};
use ratatui::{buffer::Buffer, layout::Rect};

fn text(buffer: &Buffer, area: Rect) -> String {
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render(monitor: &AgentMonitor) -> (String, String) {
    let jobs = Rect::new(0, 0, 100, 7);
    let history = Rect::new(0, 7, 100, 4);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 100, 11));
    jobs_window::render(
        monitor.jobs(),
        &[],
        jobs,
        &mut buffer,
        Theme::Dark,
        &WindowUi::default(),
        false,
    );
    let rows = terminal_aggregate(monitor, monitor.jobs());
    finished_window::render(
        &rows,
        history,
        &mut buffer,
        Theme::Dark,
        &WindowUi::default(),
        false,
        None,
    );
    (text(&buffer, jobs), text(&buffer, history))
}

#[test]
fn suspended_row_and_three_recent_jobs_coexist_with_sixty_outcomes_and_one_linked_child()
-> TestResult {
    let base = Timestamp::from_second(1_767_225_600).map_err(ctx("timestamp"))?;
    let mut jobs = vec![job_in("held-job", JobState::Suspended)];
    for n in 1..=60i64 {
        let state = if n % 6 == 0 {
            JobState::Failed
        } else {
            JobState::Succeeded
        };
        jobs.push(JobRow {
            ended_at: Some(
                base.checked_add(jiff::SignedDuration::from_secs(n))
                    .map_err(ctx("end"))?,
            ),
            ..with_origin(job_in(&format!("j-{n:02}"), state), tool("job.start"))
        });
    }
    // Timestamps, not snapshot position, determine the three recent rows.
    jobs.reverse();
    let mut ui = WindowUi::default();
    ui.toggle_job_history();
    let keys = jobs_window::row_keys(&jobs, &ui);
    assert_eq!(keys, ["held-job", "j-60", "j-59", "j-58"]);
    ui.select_edge(true, &keys);
    assert_eq!(jobs_window::selected_job(&jobs, &ui).as_deref(), Some("j-58"));

    let mut monitor = AgentMonitor::default();
    monitor.set_jobs(jobs.clone());
    let (active, finished) = render(&monitor);
    assert_eq!(
        jobs_window::row_keys(monitor.jobs(), &WindowUi::default()),
        ["held-job"]
    );
    assert!(active.contains("held-job"), "{active}");
    assert!(
        active.contains("+60") && !active.contains("j-60"),
        "{active}"
    );
    assert!(
        finished.contains("✓ 50") && finished.contains("✗ 10"),
        "{finished}"
    );
    assert!(
        finished.contains("tool:job.start ×60 ✓50 ✗10"),
        "{finished}"
    );
    assert!(!finished.contains("held-job"));
    let rows = terminal_aggregate(&monitor, monitor.jobs());
    let summary = row_of(&rows, "tool:job.start")?;
    assert_eq!(
        (summary.total, summary.listed(), summary.unseen_failures),
        (60, 50, 10)
    );
    let area = Rect::new(0, 0, 110, 60);
    let mut detail = Buffer::empty(area);
    finished_window::ConstituentsView::new(summary).render(area, &mut detail, Theme::Dark);
    let list = text(&detail, area);
    assert!(
        list.contains(&finished_window::listing_text(summary)),
        "{list}"
    );
    for n in 11..=60 {
        assert!(list.contains(&format!("j-{n:02}")), "missing {n}");
    }
    assert!(!list.contains("j-10"));
    done(&mut monitor, "linked-agent", "uia-worker");
    jobs.push(with_origin(
        job_in("linked-job", JobState::Succeeded),
        child("linked-agent"),
    ));
    monitor.set_jobs(jobs);
    let (active, finished) = render(&monitor);
    assert!(!active.contains("linked-job"), "{active}");
    assert!(
        finished.contains("✓ 51") && finished.contains("✗ 10"),
        "{finished}"
    );
    assert!(finished.contains("uia-worker ×1 ✓1"), "{finished}");
    assert_eq!(running_job_count(monitor.jobs()), 1);
    Ok(())
}

#[test]
fn mixed_end_times_keep_attention_order_and_break_ties_by_reverse_snapshot() -> TestResult {
    let tie = Timestamp::from_second(1_767_225_600).map_err(ctx("tie"))?;
    let newest = Timestamp::from_second(1_767_225_601).map_err(ctx("newest"))?;
    let later = Timestamp::from_second(1_767_225_602).map_err(ctx("unresolved"))?;
    let completed = |id: &str, ended_at: Option<Timestamp>| JobRow {
        ended_at,
        ..with_origin(job_in(id, JobState::Succeeded), tool("job.start"))
    };
    let mut monitor = AgentMonitor::default();
    monitor.set_jobs(vec![
        completed("newest", Some(newest)),
        JobRow {
            suspension_unresolved: true,
            ended_at: Some(later),
            ..job_in("held", JobState::Failed)
        },
        completed("tie-b", Some(tie)),
        job_in("running", JobState::Running),
        completed("tie-c", Some(tie)),
        job_in("frozen", JobState::Suspended),
        completed("tie-a", Some(tie)),
        completed("undated", None),
    ]);
    let jobs = monitor.jobs();
    let mut ui = WindowUi::default();
    let attention = ["held", "running", "frozen"];
    assert_eq!(jobs_window::row_keys(jobs, &ui), attention);
    ui.toggle_job_history();
    let keys = jobs_window::row_keys(jobs, &ui);
    // Only two tied rows fit. The later snapshot entries win, irrespective of ID.
    assert_eq!(keys, ["held", "running", "frozen", "newest", "tie-a", "tie-c"]);
    assert_eq!(older_job_count(jobs), 2);
    ui.select_edge(true, &keys);
    assert_eq!(jobs_window::selected_job(jobs, &ui).as_deref(), Some("tie-c"));
    // A refresh moves tie-c up a row and admits tie-b at the old cursor index.
    let mut refreshed = jobs.to_vec();
    refreshed.retain(|row| row.id != "newest");
    assert_eq!(
        jobs_window::selected_job(&refreshed, &ui).as_deref(),
        Some("tie-c")
    );
    ui.hide_job_history();
    assert_eq!(jobs_window::row_keys(jobs, &ui), attention);
    assert_eq!(jobs_window::selected_job(jobs, &ui).as_deref(), Some("frozen"));

    // The grouped history still includes both the excluded tie and the undated job.
    let rows = terminal_aggregate(&monitor, jobs);
    let summary = row_of(&rows, "tool:job.start")?;
    assert_eq!((summary.total, summary.listed()), (5, 5));
    Ok(())
}
