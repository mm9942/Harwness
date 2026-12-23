//! Advisory rows live on one bounded SDK read. Navigation is a second read
//! of the identical page. It can select an Inbox row, never prepare an answer.

use std::cell::RefCell;

use harwness_sdk::{AssignedIncident, AssignmentAdvice, DodPageCursor, DodSnapshot};

use super::{HostedDod, Tab, clean};
use crate::i18n::{current_language, tr};

mod advice;
pub use advice::detail_lines;

pub(super) const LOCATE: &str = "Enter Recheck and locate this question in Inbox";

#[derive(Default)]
pub(super) struct Guide {
    page: Option<DodPageCursor>,
    painted: RefCell<Option<AssignedIncident>>,
    drawn: Option<AssignedIncident>,
    navigation: Option<Box<Navigation>>,
}

struct Navigation {
    previous: DodSnapshot,
    row: AssignedIncident,
}

impl Navigation {
    fn resolve(self, fresh: &DodSnapshot) -> Option<usize> {
        // Both views must still resolve the original exact ticket. The SDK
        // checks the visit, negotiated projection, age, coverage and expiry.
        let previous = self.previous.assigned_question(&self.row)?;
        same_occurrence(
            (&self.previous.source, self.previous.as_of_unix),
            (&fresh.source, fresh.as_of_unix),
            &self.row,
            fresh.current_assignments(),
            |row| {
                let question = fresh.assigned_question(row)?;
                if previous.sensor() != question.sensor()
                    || previous.severity() != question.severity()
                    || previous.asked_unix() != question.asked_unix()
                    || previous.expires_unix() != question.expires_unix()
                {
                    return None;
                }
                fresh
                    .inbox
                    .as_ref()?
                    .questions
                    .iter()
                    .position(|q| std::ptr::eq(q, question))
            },
        )
    }
}

fn same_occurrence<'a, S: PartialEq>(
    before: (&S, i64),
    after: (&S, i64),
    original: &AssignedIncident,
    current: impl Iterator<Item = &'a AssignedIncident>,
    locate: impl FnOnce(&AssignedIncident) -> Option<usize>,
) -> Option<usize> {
    if before.0 != after.0
        || after.1 < before.1
        || after.1 >= original.expires_unix
        || original.ticket.is_none()
        || original.advice != AssignmentAdvice::AwaitingOwner
    {
        return None;
    }
    let mut exact = current.filter(|row| *row == original);
    let incident = exact.next()?;
    if exact.next().is_some() {
        return None;
    }
    locate(incident)
}

impl Guide {
    pub(super) fn clear_draw(&mut self) {
        self.painted.take();
        self.drawn = None;
    }

    pub(super) fn start_draw(&self) {
        self.painted.take();
    }

    pub(super) fn did_draw(&mut self) -> bool {
        let painted = self.painted.take();
        let changed = self.drawn != painted;
        self.drawn = painted;
        changed
    }

    pub(super) fn cancel_navigation(&mut self) {
        self.navigation = None;
    }

    pub(super) fn begin_read(&mut self, after: Option<DodPageCursor>) {
        self.clear_draw();
        self.cancel_navigation();
        self.page = after;
    }

    pub(super) fn body(&self, view: &DodSnapshot, index: usize) -> String {
        if !view.assignments_supported {
            return format!(
                "This read did not include assistant assignment support. The operator inbox is independent.\n\n{}",
                choose_hint()
            );
        }
        let current: Vec<_> = view.current_assignments().collect();
        let Some(row) = current.get(index).copied() else {
            return format!(
                "No current assignment on this page. Press r to refresh.\n\n{}",
                choose_hint()
            );
        };
        let linked = view.assigned_question(row).is_some();
        if linked {
            self.painted.replace(Some(row.clone()));
        }
        let text = describe(row, index, current.len(), view.as_of_unix, linked);
        // The question control stays above, so it never needs scrolling.
        let details = view
            .assignment_details_supported
            .then(|| detail_lines(current_language(), view.assignment_detail(row)));
        with_details(text, details)
    }
}

impl HostedDod {
    /// A page may expire without any network update or key press. Drop
    /// withdrawn rows and invalidate the selection before another key can
    /// target a successor that moved into the same position.
    pub(super) fn expire_assignments(&mut self) -> bool {
        if self
            .guide
            .navigation
            .as_ref()
            .is_some_and(|nav| nav.previous.assigned_question(&nav.row).is_none())
        {
            self.guide.cancel_navigation();
        }
        let Some(view) = self.snapshot.as_mut() else {
            return false;
        };
        if view.current_assignments().count() == view.assignments.len() {
            return false;
        }
        let remaining = view.current_assignments().cloned().collect();
        view.assignments = remaining;
        self.guide.clear_draw();
        if self.tab == Tab::Assignments {
            self.selected = 0;
            self.evidence_scroll.take();
            self.row_action.invalidate();
        }
        true
    }

    pub(super) fn locate_assigned_question(&mut self) {
        let Some(view) = self.snapshot.as_ref() else {
            return;
        };
        let Some(row) = self.guide.drawn.as_ref() else {
            return;
        };
        if self.source.is_none()
            || self.pending.is_some()
            || view.current_assignments().nth(self.selected) != Some(row)
            || view.assigned_question(row).is_none()
        {
            self.guide.clear_draw();
            self.row_action.invalidate();
            return;
        }
        let row = row.clone();
        let Some(previous) = self.snapshot.take() else {
            return;
        };
        self.read(self.guide.page.clone());
        self.guide.navigation = Some(Box::new(Navigation { previous, row }));
        self.notice = "Rechecking the assignment and question on the pinned source…".into();
    }

    pub(super) fn finish_assignment_read(&mut self) {
        let Some(nav) = self.guide.navigation.take() else {
            return;
        };
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        if snapshot.source != nav.previous.source || snapshot.as_of_unix < nav.previous.as_of_unix {
            self.snapshot = None;
            self.add_notice("Source changed. Refresh the pinned visit.");
            return;
        }
        if self.tab != Tab::Assignments {
            return;
        }
        if let Some(index) = nav.resolve(snapshot) {
            // The refreshed Inbox must itself be drawn and selected by a
            // separate key press before the existing human review opens.
            self.tab = Tab::Inbox;
            self.selected = index;
            self.add_notice("Exact question located. Review it in the operator inbox.");
        } else {
            self.add_notice("Assignment or question changed. No question selected.");
        }
    }
}

fn describe(
    row: &AssignedIncident,
    index: usize,
    total: usize,
    as_of: i64,
    linked: bool,
) -> String {
    let advice = match row.advice {
        AssignmentAdvice::MonitorOnly => "Observation only",
        AssignmentAdvice::ReviewCoverage => "Sensor coverage needs review",
        AssignmentAdvice::InspectControls => "Control status needs review",
        AssignmentAdvice::AwaitingOwner => "Awaiting an operator decision",
    };
    let mut lines = vec![
        format!(
            "Assignment {} of {total} · snapshot {as_of} · expires {}",
            index + 1,
            row.expires_unix
        ),
        format!(
            "Assistant {} · instance {}",
            clean(&row.assistant_name),
            clean(&row.assistant_instance)
        ),
        format!("Rule {} · {advice}", clean(&row.rule)),
        format!("Finding {}", clean(&row.finding_id)),
        format!("Record {}", clean(&row.record_digest)),
        "Advisory only. Operator decisions require separate permission.".into(),
    ];
    if linked {
        lines.push(LOCATE.into());
    } else {
        lines.push("No verified question link on this page.".into());
    }
    lines.push(format!(
        "Sentinel {} · occurrence {}",
        clean(&row.sentinel),
        row.sequence
    ));
    lines.push(format!(
        "Coordinator epoch {} · assignment revision {} · grant revision {}",
        row.coordinator_epoch, row.assignment_revision, row.grant_revision
    ));
    lines.push(choose_hint().into());
    lines.join("\n")
}

/// None for an older host, whose view stays exactly as it was.
fn with_details(text: String, details: Option<Vec<String>>) -> String {
    match details {
        Some(lines) => format!("{text}\n\n{}", lines.join("\n")),
        None => text,
    }
}

/// This page only reads. The choice belongs to the owner's assistant view.
fn choose_hint() -> &'static str {
    tr(
        "uia_defense.dod_hint",
        "To choose which assistant watches this server, open /assistant and select Server protection.",
    )
}

#[cfg(test)]
mod tests;
