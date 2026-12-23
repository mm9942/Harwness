//! One page for everything the selected assistant is working on. The host
//! derives every state. This client only reads and shows it.

use std::time::{Duration, Instant};

use clap::ValueEnum;
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_WORK_PAGE, AssistantPresence, AssistantWorkDetail, AssistantWorkFilter as Filter,
    AssistantWorkGap as Gap, AssistantWorkListAction as Request, AssistantWorkListReply as Reply,
    AssistantWorkListResult as Outcome, AssistantWorkOpen as Open, AssistantWorkPlanKind,
    AssistantWorkRow as Row,
};
use harw_tui::{
    hosted::personal::slots::{
        Domain,
        work_list::{self as text, Action},
    },
    i18n::{tr_args_for, tr_for},
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, optional,
    projection_deadline,
};
use super::follow::{READ_INTERVAL, READ_TIMEOUT};
use crate::output::Printer;

/// The probe precedes other commands, so it must not hold them up for long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// One hour of `activity --follow`.
const FOLLOW_ROUNDS: u32 = 120;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StateArg {
    Running,
    Waiting,
    Finished,
}

impl From<StateArg> for Filter {
    fn from(state: StateArg) -> Self {
        match state {
            StateArg::Running => Self::Running,
            StateArg::Waiting => Self::Waiting,
            StateArg::Finished => Self::Finished,
        }
    }
}

#[derive(Debug, clap::Args)]
pub(in crate::attach_cmd::hosted::personal) struct TasksArgs {
    /// Nur laufende, wartende oder beendete Arbeit.
    #[arg(long, value_enum)]
    state: Option<StateArg>,
    /// Nächste Seite mit dem Wert der vorherigen Seite und demselben --state.
    #[arg(long, value_name = "CURSOR")]
    after: Option<String>,
    /// Zeigt genau einen Eintrag der Liste.
    #[arg(long, value_name = "HANDLE", conflicts_with_all = ["state", "after"])]
    work: Option<String>,
}

impl TasksArgs {
    pub(in crate::attach_cmd::hosted::personal) fn action(self) -> Action {
        match self.work {
            Some(work) => Action::Detail { work },
            None => Action::Page {
                state: self.state.map(Filter::from),
                after: self.after,
            },
        }
    }
}

/// What this session knows about the work of the current selection. A changed
/// selection clears it together with every other projection.
#[derive(Default)]
pub(in crate::attach_cmd::hosted::personal) struct WorkView {
    seen: Option<Seen>,
    /// Last attempt, successful or not. It limits the probes.
    asked: Option<Instant>,
    /// Never together with a followed reference.
    pub(super) following: Option<Following>,
}

struct Seen {
    presence: AssistantPresence,
    until: Instant,
}

pub(super) struct Following {
    pub(super) work: String,
    pub(super) binding: String,
}

/// Whole seconds are enough for a person.
fn time(at: Timestamp) -> String {
    Timestamp::from_second(at.as_second())
        .unwrap_or(at)
        .to_string()
}

fn presence_line(language: UiLanguage, presence: &AssistantPresence) -> String {
    let (key, english) = match (presence.reason.is_some(), presence.since.is_some()) {
        (false, false) => ("uia_work_list.now", "Now: {state}"),
        (true, false) => ("uia_work_list.now_reason", "Now: {state} · {reason}"),
        (false, true) => ("uia_work_list.now_since", "Now: {state} · since {time}"),
        (true, true) => (
            "uia_work_list.now_reason_since",
            "Now: {state} · {reason} · since {time}",
        ),
    };
    let reason = presence
        .reason
        .map_or("", |reason| text::reason(language, reason));
    let since = presence.since.map(time).unwrap_or_default();
    tr_args_for(
        language,
        key,
        english,
        &[
            ("state", text::presence(language, presence.state)),
            ("reason", reason),
            ("time", &since),
        ],
    )
}

/// An expired state is named as such and never shown as current.
fn header(language: UiLanguage, seen: &Seen, now: Instant) -> String {
    if now >= seen.until {
        return tr_for(
            language,
            "uia_work_list.stale",
            "The status is out of date.",
        )
        .into();
    }
    presence_line(language, &seen.presence)
}

fn offer(report: &mut Report, label: String, action: Action) {
    report.view.options.push(OptionRow {
        label,
        command: Command::Domain(Domain::WorkList(action)),
        confirmation: None,
    });
}

const fn state_flag(state: Option<Filter>) -> &'static str {
    match state {
        None => "",
        Some(Filter::Running) => " --state running",
        Some(Filter::Waiting) => " --state waiting",
        Some(Filter::Finished) => " --state finished",
    }
}

impl Chat {
    fn may_see_work(&self) -> bool {
        self.enrolled_owner_candidate()
            && self.permissions.as_ref().is_some_and(|permissions| {
                permissions
                    .capabilities
                    .contains(&Capability::ObserveActivity)
            })
    }

    /// Offered only after this host has answered once for this selection.
    pub(in crate::attach_cmd::hosted::personal) fn work_offered(&self) -> bool {
        self.may_see_work() && self.work.seen.is_some()
    }

    pub(in crate::attach_cmd::hosted::personal) fn work_header(&self) -> Option<String> {
        let seen = self.work.seen.as_ref()?;
        Some(header(self.language, seen, Instant::now()))
    }

    /// `None` means that this host does not serve the list right now. A lost
    /// right or a changed coordinator is an error.
    pub(super) async fn read_work(
        &self,
        action: Request,
        limit: Duration,
    ) -> Result<Option<(Reply, Instant)>, String> {
        self.require(Capability::ObserveActivity)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        self.verify().await?;
        let start = Instant::now();
        let call = self.client.work_list(&self.selection, grant, action);
        let Ok(reply) = tokio::time::timeout(limit, call).await else {
            return Ok(None);
        };
        let Some(reply) = optional(reply)? else {
            return Ok(None);
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        Ok(Some((reply, until)))
    }

    fn see_work(&mut self, reply: &Reply, until: Instant) {
        self.work.seen = Some(Seen {
            presence: reply.presence.clone(),
            until,
        });
    }

    /// Find out whether the host serves the list, at most once per interval.
    /// A missing or slow function only stays hidden. Commands for the list
    /// itself skip this, because a slow probe would refuse them.
    pub(in crate::attach_cmd::hosted::personal) async fn probe_work(
        &mut self,
    ) -> Result<(), String> {
        if !self.may_see_work() {
            self.work.seen = None;
            return Ok(());
        }
        if self
            .work
            .asked
            .is_some_and(|asked| asked.elapsed() < READ_INTERVAL)
        {
            return Ok(());
        }
        self.work.asked = Some(Instant::now());
        self.work.seen = None;
        let action = Request::Page {
            state: None,
            after: None,
            limit: 1,
        };
        if let Some((reply, until)) = self.read_work(action, PROBE_TIMEOUT).await? {
            self.see_work(&reply, until);
        }
        Ok(())
    }

    pub(in crate::attach_cmd::hosted::personal) async fn work(
        &mut self,
        action: Action,
    ) -> Result<Report, String> {
        if !self.may_see_work() {
            return Err(self
                .label(
                    "uia_work_list.not_authorized",
                    "This device may not see the jobs.",
                )
                .into());
        }
        let page = |state, after| Request::Page {
            state,
            after,
            limit: ASSISTANT_WORK_PAGE,
        };
        let (request, state) = match action {
            Action::Open => (page(None, None), None),
            Action::Page { state, after } => (page(state, after), state),
            Action::Detail { work } => (Request::Detail { work }, None),
            Action::Follow { work, enable } => {
                self.set_following_work(work, enable)?;
                return self.history(None, None, None).await;
            }
        };
        self.work.asked = Some(Instant::now());
        self.work.seen = None;
        let Some((reply, until)) = self.read_work(request, READ_TIMEOUT).await? else {
            return Err(self
                .label(
                    "uia_work_list.unavailable",
                    "The job list is not available right now.",
                )
                .into());
        };
        self.see_work(&reply, until);
        self.work_report(&reply, state, until)
    }

    fn work_report(
        &self,
        reply: &Reply,
        state: Option<Filter>,
        until: Instant,
    ) -> Result<Report, String> {
        let mut report = self.report(
            text::title(self.language),
            json!({
                "presence": reply.presence, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "result": reply.result,
            }),
        )?;
        // Only this page ends with the answer, not the whole selection.
        let deadline = report.view.valid_until.map_or(until, |own| own.min(until));
        report.view.valid_until = Some(deadline);
        let presence = presence_line(self.language, &reply.presence);
        report.view.rows.push(presence);
        match &reply.result {
            Outcome::Page { rows, next, gaps } => {
                self.show_work_page(&mut report, rows, next.as_deref(), gaps, state);
            }
            Outcome::Detail { detail } => self.work_detail(&mut report, detail),
        }
        Ok(report)
    }

    fn show_work_page(
        &self,
        report: &mut Report,
        rows: &[Row],
        next: Option<&str>,
        gaps: &[Gap],
        state: Option<Filter>,
    ) {
        if !gaps.is_empty() {
            let incomplete = self.label("uia_work_list.incomplete", "This list is incomplete.");
            report.view.rows.push(incomplete.into());
            self.work_gaps(report, gaps);
        } else if rows.is_empty() {
            let empty = self.label("uia_work_list.empty", "No jobs.");
            report.view.rows.push(empty.into());
        }
        for row in rows {
            offer(
                report,
                self.work_line(row),
                Action::Detail {
                    work: row.work.clone(),
                },
            );
            report.cli_notes.push(format!("tasks --work {}", row.work));
        }
        if let Some(next) = next {
            offer(
                report,
                self.label("uia_work_list.next", "Next page").into(),
                Action::Page {
                    state,
                    after: Some(next.to_owned()),
                },
            );
            report
                .cli_notes
                .push(format!("tasks --after {next}{}", state_flag(state)));
        }
        for other in [
            None,
            Some(Filter::Running),
            Some(Filter::Waiting),
            Some(Filter::Finished),
        ] {
            if other != state {
                offer(
                    report,
                    text::filter(self.language, other).into(),
                    Action::Page {
                        state: other,
                        after: None,
                    },
                );
            }
        }
        offer(
            report,
            self.label("uia_work_list.refresh", "Refresh").into(),
            Action::Page { state, after: None },
        );
    }

    /// One line. A part the host did not report is left out here and named
    /// as not known in the detail.
    fn work_line(&self, row: &Row) -> String {
        let language = self.language;
        let mut parts = vec![text::kind(language, row.kind).to_owned()];
        parts.extend(row.title.clone());
        parts.push(text::state(language, row.state).into());
        parts.extend(
            row.waiting
                .map(|waiting| text::waiting(language, waiting).to_owned()),
        );
        let named = |key: &str, english: &'static str, value: String| {
            format!("{} {value}", self.label(key, english))
        };
        parts.push(named(
            "uia_work_list.updated",
            "Updated",
            time(row.updated_at),
        ));
        parts.extend(
            row.due_at
                .map(|due| named("uia_work_list.due", "Due", time(due))),
        );
        parts.extend(
            row.attempt
                .map(|attempt| named("personal.attempt", "Attempt", attempt.to_string())),
        );
        parts.extend(
            row.cause
                .map(|cause| text::cause(language, cause).to_owned()),
        );
        parts.extend(row.evidence_count.map(|count| {
            named(
                "uia_work_list.evidence",
                "Confirmed checks",
                count.to_string(),
            )
        }));
        parts.join(" · ")
    }

    fn work_gaps(&self, report: &mut Report, gaps: &[Gap]) {
        let gaps = gaps.iter().map(|gap| text::gap(self.language, *gap));
        report.view.rows.extend(gaps.map(str::to_owned));
    }

    fn work_detail(&self, report: &mut Report, detail: &AssistantWorkDetail) {
        let language = self.language;
        let row = &detail.row;
        let unknown = self.label("uia_work_list.unknown", "not known");
        let field = |key: &str, english: &'static str, value: Option<String>| {
            let value = value.unwrap_or_else(|| unknown.into());
            format!("{}  ·  {value}", self.label(key, english))
        };
        let mut head = vec![text::kind(language, row.kind).to_owned()];
        head.extend(row.title.clone());
        let mut state = text::state(language, row.state).to_owned();
        if let Some(waiting) = row.waiting {
            state = format!("{state} · {}", text::waiting(language, waiting));
        }
        let rows = &mut report.view.rows;
        rows.extend([
            head.join(" · "),
            field("personal.state", "State", Some(state)),
            field(
                "personal.job_revision",
                "Revision",
                Some(row.revision.to_string()),
            ),
            field("uia_work_list.started", "Started", row.started_at.map(time)),
            field(
                "uia_work_list.updated",
                "Updated",
                Some(time(row.updated_at)),
            ),
        ]);
        if let Some(due) = row.due_at {
            rows.push(field("uia_work_list.due", "Due", Some(time(due))));
        }
        rows.extend([
            field(
                "personal.attempt",
                "Attempt",
                row.attempt.map(|attempt| attempt.to_string()),
            ),
            field(
                "uia_work_list.cause",
                "Reason",
                row.cause.map(|cause| text::cause(language, cause).into()),
            ),
            field(
                "uia_work_list.evidence",
                "Confirmed checks",
                row.evidence_count.map(|count| count.to_string()),
            ),
        ]);
        rows.extend(detail.evidence.iter().map(|item| item.label.clone()));
        if let Some(plan) = &detail.plan {
            let id = plan
                .title
                .as_ref()
                .map_or_else(|| plan.id.clone(), |title| format!("{title} · {}", plan.id));
            rows.push(match plan.target {
                AssistantWorkPlanKind::Goal => field("uia_work_list.goal", "Linked goal", Some(id)),
                AssistantWorkPlanKind::Plan => field("uia_work_list.plan", "Linked plan", Some(id)),
            });
        }
        if let Some(summary) = &detail.summary {
            rows.push(field(
                "uia_work_list.summary",
                "Summary",
                Some(summary.clone()),
            ));
        }
        if let Some(result) = &detail.result {
            rows.push(text::result(language, result));
        }
        if detail
            .result
            .is_some_and(|result| result.requires_owner_acceptance)
        {
            rows.push(
                self.label(
                    "uia_work_list.acceptance",
                    "The result still needs your acceptance.",
                )
                .into(),
            );
        }
        match &detail.open {
            Some(Open::Job { node, job }) => rows.push(self.translated(
                "uia_work_list.opens",
                "Job {job} on {node}",
                &[("job", job.as_str()), ("node", node.as_str())],
            )),
            Some(Open::Session { node, session }) => rows.push(self.translated(
                "uia_work_list.opens_session",
                "Session {session} on {node}",
                &[("session", session.as_str()), ("node", node.as_str())],
            )),
            None => {}
        }
        rows.extend(text::attribution(language, detail.attribution.as_ref()));
        if !detail.history.is_empty() {
            rows.push(self.label("uia_work_list.history", "History").into());
        }
        rows.extend(detail.history.iter().map(|step| {
            let state = text::state(language, step.state);
            let attempt = step.attempt.map_or_else(String::new, |attempt| {
                format!(" · {} {attempt}", self.label("personal.attempt", "Attempt"))
            });
            format!("{} · {state}{attempt}", time(step.at))
        }));
        self.work_gaps(report, &detail.gaps);
        if let Some(parent) = detail
            .attribution
            .as_ref()
            .and_then(|found| found.parent_work.clone())
        {
            let label = self.label("uia_work_list.parent_open", "Open the parent work");
            offer(report, label.into(), Action::Detail { work: parent });
        }

        let enable = !self.follows_work(&row.work);
        let label = if enable {
            self.label("uia_work_list.follow", "Show this status in the chat")
        } else {
            self.label(
                "uia_work_list.unfollow",
                "Stop showing this status in the chat",
            )
        };
        offer(
            report,
            label.into(),
            Action::Follow {
                work: row.work.clone(),
                enable,
            },
        );
        let back = self.label("uia_work_list.back", "Back to the list");
        offer(report, back.into(), Action::Open);
    }

    /// Print the running work whenever it changes. It only reads, stops at the
    /// first error and never asks again on its own after one.
    pub(in crate::attach_cmd::hosted::personal) async fn follow_activity(
        &mut self,
        printer: &Printer,
    ) -> Result<(), String> {
        let mut last = None;
        for round in 0..FOLLOW_ROUNDS {
            if round != 0 {
                tokio::time::sleep(READ_INTERVAL).await;
            }
            self.refresh(None).await?;
            self.selected()?;
            let mut report = self
                .work(Action::Page {
                    state: Some(Filter::Running),
                    after: None,
                })
                .await?;
            self.verify().await?;
            if report.view.expired() {
                return Err(CHANGED.into());
            }
            // The times of the answer itself change with every read.
            let data = &report.json["data"];
            let shown = json!([data["presence"], data["result"]]);
            if last.as_ref() != Some(&shown) {
                report.view.rows.append(&mut report.cli_notes);
                printer.value(&report.view.text(), report.json)?;
                last = Some(shown);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use harw_protocol::uia::{AssistantPresenceReason, AssistantPresenceState};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        tasks: TasksArgs,
    }

    fn parse(args: &[&str]) -> Result<Action, clap::Error> {
        Line::try_parse_from(["tasks"].into_iter().chain(args.iter().copied()))
            .map(|line| line.tasks.action())
    }

    #[test]
    fn one_entry_cannot_be_combined_with_a_page() -> TestResult {
        assert!(matches!(
            parse(&["--state", "running"])?,
            Action::Page {
                state: Some(Filter::Running),
                after: None
            }
        ));
        assert!(matches!(
            parse(&["--after", "c1", "--state", "finished"])?,
            Action::Page {
                state: Some(Filter::Finished),
                after: Some(after)
            } if after == "c1"
        ));
        assert!(matches!(
            parse(&["--work", "w-1"])?,
            Action::Detail { work } if work == "w-1"
        ));
        assert!(parse(&["--work", "w-1", "--after", "c1"]).is_err());
        assert!(parse(&["--work", "w-1", "--state", "running"]).is_err());
        assert!(parse(&["--state", "unknown"]).is_err());
        for state in [Filter::Running, Filter::Waiting, Filter::Finished] {
            let flag: Vec<_> = state_flag(Some(state)).split_whitespace().collect();
            assert!(matches!(
                parse(&flag)?,
                Action::Page { state: Some(parsed), .. } if parsed == state
            ));
        }
        Ok(())
    }

    #[test]
    fn an_expired_status_is_never_shown_as_current() -> TestResult {
        let now = Instant::now();
        let mut seen = Seen {
            presence: AssistantPresence {
                state: AssistantPresenceState::Reasoning,
                since: Some(Timestamp::from_second(0)?),
                reason: Some(AssistantPresenceReason::Work),
                work: None,
            },
            until: now + Duration::from_secs(1),
        };
        let english = UiLanguage::English;
        assert_eq!(
            header(english, &seen, now),
            "Now: Thinking · see the job list · since 1970-01-01T00:00:00Z"
        );
        assert_eq!(
            header(english, &seen, seen.until),
            "The status is out of date."
        );
        seen.presence.since = None;
        seen.presence.reason = None;
        assert_eq!(header(english, &seen, now), "Now: Thinking");
        Ok(())
    }
}
