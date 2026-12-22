//! Teams that work with the assistant. Every page is one host read. A draft is
//! plain local data, and only a host preview makes one change confirmable.
//! Nothing is sent twice, and texts of other assistants stay unverified data.

use std::{num::NonZeroU64, time::Instant};

use harw_config::UiLanguage;
use harw_protocol::uia::{AssistantStepEvidence, AssistantStepProposal};
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            teams::{
                Action, CoordinatorForm, Field, Form, GroupForm, Input, RequestForm, blocked,
                field, kind, outcome, role, state, title,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harwness_sdk::{
    ASSISTANT_COOPERATION_ROWS, AssistantBlockedReason, AssistantContribution,
    AssistantContributionKind as Kind, AssistantContributionReceipt, AssistantContributionSpec,
    AssistantCooperationAction as Call, AssistantCooperationChange as Change,
    AssistantCooperationGrant as Grant, AssistantCooperationReply as Reply,
    AssistantCooperationRequest, AssistantCooperationResult as Outcome, AssistantGroup as Group,
    AssistantGroupContent, AssistantGroupGoal as Goal, AssistantInstanceId, AssistantSharedItem,
    RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, Snapshot, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.teams(action))
}

enum Refusal {
    /// The function is not installed for this device.
    NotOffered,
    /// The owner has not released it, or only for reading.
    NotShared,
    /// The release of the shown page is no longer the current one.
    Changed,
}

enum Answer {
    /// The reply, the start of the call and the token of the next page.
    Reply(Box<Reply>, Instant, String),
    Refused(Refusal),
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing release. If the call named the
/// release of a page, there may be a newer one, which only a new read can tell.
fn refusal(error: &SdkError, bound: bool) -> Option<Refusal> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Refusal::NotOffered)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(if bound {
            Refusal::Changed
        } else {
            Refusal::NotShared
        }),
        _ => None,
    }
}

/// Binds a page and its rows to the exact selection, grant and release.
fn token(
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
    sharing: NonZeroU64,
) -> Result<String, String> {
    let digest = digest(&(
        "harw.cli.personal.teams.v1",
        binding,
        selection,
        grant,
        sharing,
    ))?;
    Ok(format!("{sharing}.{digest}"))
}

/// The release of the page that this token came from.
fn reviewed(
    review: &str,
    binding: &str,
    selection: &str,
    grant: NonZeroU64,
) -> Result<NonZeroU64, String> {
    let sharing = review
        .split_once('.')
        .and_then(|(sharing, _)| sharing.parse().ok())
        .ok_or(CHANGED)?;
    if token(binding, selection, grant, sharing)? != review {
        return Err(CHANGED.into());
    }
    Ok(sharing)
}

/// The same draft always names the same request, so the host can tell a
/// repeated request from another one.
fn change(form: &Form) -> Result<Option<Change>, String> {
    let change = match form {
        Form::Group(form) => {
            let Some(content) = form.content() else {
                return Ok(None);
            };
            match form.expected {
                Some(expected) => Change::UpdateGroup {
                    id: form.id.clone(),
                    expected,
                    content: Box::new(content),
                },
                None => Change::CreateGroup {
                    id: if form.id.is_empty() {
                        let name = digest(&("harw.cli.personal.teams.group.v1", &content))?;
                        format!("team-{}", &name[..32])
                    } else {
                        form.id.clone()
                    },
                    content: Box::new(content),
                },
            }
        }
        Form::Request(form) => {
            let Some(spec) = form.spec() else {
                return Ok(None);
            };
            Change::RequestContribution {
                request_id: digest(&(
                    "harw.cli.personal.teams.request.v1",
                    &form.grant,
                    form.grant_revision,
                    &spec,
                ))?,
                group: form.group.clone(),
                grant: form.grant.clone(),
                grant_revision: form.grant_revision,
                recipient: form.recipient.clone(),
                kind: form.kind,
                spec: Box::new(spec),
            }
        }
        // Each member is its own change, see `coordinators`.
        Form::Coordinator(_) => return Ok(None),
    };
    Ok(change.validate().is_ok().then_some(change))
}

/// What every row of one page needs.
struct Context<'a> {
    language: UiLanguage,
    own: &'a AssistantInstanceId,
    review: &'a str,
    writable: bool,
    checked: Timestamp,
}

type Shown = (Vec<String>, Vec<OptionRow>);

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::Teams(action)),
        confirmation: None,
    }
}

/// Keeps every line of a foreign text under its heading.
fn indented(rows: &mut Vec<String>, text: &str) {
    rows.extend(text.lines().map(|line| format!("  {line}")));
}

fn listed(rows: &mut Vec<String>, heading: &str, texts: &[String]) {
    if !texts.is_empty() {
        rows.push(heading.to_owned());
        for text in texts {
            rows.extend(text.lines().enumerate().map(|(index, line)| {
                let mark = if index == 0 { "-" } else { " " };
                format!("  {mark} {line}")
            }));
        }
    }
}

impl Context<'_> {
    fn text(&self, key: &str, english: &'static str) -> &'static str {
        tr_for(self.language, key, english)
    }

    fn with(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        tr_args_for(self.language, key, english, args)
    }

    /// None is unknown, which is distinct from zero.
    fn number(&self, value: Option<u64>) -> String {
        value.map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |value| value.to_string(),
        )
    }

    fn call(&self, label: String, action: Call, about: Option<String>) -> OptionRow {
        let action = Action::Call {
            action: Box::new(action),
            review: Some(self.review.to_owned()),
            about,
            until: None,
        };
        offer(label, action)
    }

    fn preview(&self, label: String, change: Change, about: String) -> OptionRow {
        self.call(label, Call::Preview { change }, Some(about))
    }

    fn draft(&self, label: String, form: Form) -> OptionRow {
        let action = Action::Form {
            form: Box::new(form),
            review: self.review.to_owned(),
            check: false,
        };
        offer(label, action)
    }

    fn reload(&self) -> OptionRow {
        let label = self.text("uia_teams.reload", "Read the teams again");
        offer(label.into(), Action::Open)
    }

    fn assistant(&self, instance: &AssistantInstanceId) -> String {
        if instance == self.own {
            self.with(
                "uia_teams.own",
                "{id} (this assistant)",
                &[("id", instance.as_str())],
            )
        } else {
            instance.as_str().to_owned()
        }
    }

    fn stale(&self, stale: Option<bool>) -> &'static str {
        match stale {
            Some(true) => self.text("uia_teams.stale", "The plan has changed since"),
            Some(false) => self.text("uia_teams.fresh", "Matches the current plan"),
            None => self.text("uia_teams.stale_unknown", "Not compared with the plan"),
        }
    }

    fn more(&self, next: Option<u16>, page: impl FnOnce(u16) -> Call) -> Option<OptionRow> {
        let label = self.text("uia_teams.next_page", "Next page");
        next.map(|offset| self.call(label.into(), page(offset), None))
    }

    fn content(&self, content: &AssistantGroupContent) -> Vec<String> {
        let mut rows = vec![self.with(
            "uia_teams.name_line",
            "  Name: {name}",
            &[("name", &content.name)],
        )];
        for member in &content.members {
            let mut line = self.with(
                "uia_teams.member_line",
                "  Member: {member} · {role}",
                &[
                    ("member", &self.assistant(&member.instance)),
                    ("role", role(self.language, member.role)),
                ],
            );
            if member.instance == content.coordinator {
                line.push_str(" · ");
                line.push_str(self.text("uia_teams.coordinator", "Coordinates"));
            }
            rows.push(line);
        }
        match &content.goal {
            Goal::Text { text } => {
                rows.push(self.text("uia_teams.goal_line", "  Goal:").into());
                for line in text.lines() {
                    rows.push(format!("    {line}"));
                }
            }
            Goal::Plan {
                project,
                plan,
                revision,
            } => rows.push(self.with(
                "uia_teams.goal_plan_line",
                "  Goal: plan {plan} in project {project}, revision {revision}",
                &[
                    ("plan", plan),
                    ("project", project),
                    ("revision", &revision.to_string()),
                ],
            )),
        }
        rows.push(self.with(
            "uia_teams.budget_line",
            "  Budget: {tokens} tokens, {seconds} s working time",
            &[
                ("tokens", &content.budget.max_tokens.to_string()),
                ("seconds", &content.budget.wall_secs.to_string()),
            ],
        ));
        rows.push(self.deadline(content.deadline));
        rows
    }

    fn deadline(&self, deadline: Timestamp) -> String {
        self.with(
            "uia_teams.deadline_line",
            "  Deadline: {time}",
            &[("time", &deadline.to_string())],
        )
    }

    fn group(&self, row: &Group) -> Vec<String> {
        let mut head = self.with(
            "uia_teams.team_line",
            "{name} ({id}) · revision {revision}",
            &[
                ("name", &row.content.name),
                ("id", &row.id),
                ("revision", &row.revision.to_string()),
            ],
        );
        if row.archived {
            head.push_str(" · ");
            head.push_str(self.text("uia_teams.archived", "archived"));
        }
        let mut rows = vec![head];
        // The name is in the heading already.
        rows.extend(self.content(&row.content).into_iter().skip(1));
        rows.push(self.used(row.used_tokens, row.used_wall_secs));
        rows
    }

    fn used(&self, tokens: Option<u64>, seconds: Option<u64>) -> String {
        self.with(
            "uia_teams.used_line",
            "  Used: tokens {tokens}, seconds {seconds}",
            &[
                ("tokens", &self.number(tokens)),
                ("seconds", &self.number(seconds)),
            ],
        )
    }

    fn sections(&self, group: Option<&str>) -> Vec<OptionRow> {
        let group = group.map(str::to_owned);
        let rows = if group.is_some() {
            [
                self.text("uia_teams.open_grants", "Grants of this team"),
                self.text("uia_teams.open_contributions", "Contributions of this team"),
                self.text("uia_teams.open_proposals", "Suggested steps of this team"),
                self.text(
                    "uia_teams.open_evidence",
                    "Results for the plan of this team",
                ),
            ]
        } else {
            [
                self.text("uia_teams.all_grants", "All grants"),
                self.text("uia_teams.all_contributions", "All contributions"),
                self.text("uia_teams.all_proposals", "All suggested steps"),
                self.text("uia_teams.all_evidence", "All results for plans"),
            ]
        };
        let offset = 0;
        let calls = [
            Call::Grants {
                group: group.clone(),
                offset,
            },
            Call::Contributions {
                group: group.clone(),
                offset,
            },
            Call::Proposals {
                group: group.clone(),
                offset,
            },
            Call::Evidence { group, offset },
        ];
        rows.into_iter()
            .zip(calls)
            .map(|(label, call)| self.call(label.into(), call, None))
            .collect()
    }

    fn groups(&self, rows: &[Group], next: Option<u16>, archived: bool) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        if rows.is_empty() {
            text.push(self.text("uia_teams.none", "No teams.").into());
        }
        for row in rows {
            text.extend(self.group(row));
            options.push(offer(
                self.with(
                    "uia_teams.show_team",
                    "Open team: {name} ({id})",
                    &[("name", &row.content.name), ("id", &row.id)],
                ),
                Action::Show {
                    team: Box::new(row.clone()),
                    writable: self.writable,
                    checked: self.checked,
                    review: self.review.to_owned(),
                },
            ));
        }
        options.extend(self.more(next, |offset| Call::Groups { archived, offset }));
        if self.writable {
            options.push(self.draft(
                self.text("uia_teams.create", "New team").into(),
                Form::Group(GroupForm::new(self.own.clone(), self.checked)),
            ));
        }
        options.extend(self.sections(None));
        let label = if archived {
            self.text("uia_teams.hide_archived", "Hide archived teams")
        } else {
            self.text("uia_teams.show_archived", "Also show archived teams")
        };
        let offset = 0;
        options.push(self.call(
            label.into(),
            Call::Groups {
                archived: !archived,
                offset,
            },
            None,
        ));
        (text, options)
    }

    fn team(&self, row: &Group) -> Shown {
        let mut options = self.sections(Some(&row.id));
        if self.writable && !row.archived {
            options.extend(self.team_changes(row));
        }
        options.push(self.reload());
        (self.group(row), options)
    }

    fn team_changes(&self, row: &Group) -> Vec<OptionRow> {
        let content = &row.content;
        let about = format!("{} ({})", content.name, row.id);
        let mut options = vec![self.draft(
            self.text("uia_teams.edit", "Edit this team").into(),
            Form::Group(GroupForm::edit(row, self.checked)),
        )];
        if content.members.len() > 1 {
            options.push(
                self.draft(
                    self.text("uia_teams.reassign", "Choose another coordinator")
                        .into(),
                    Form::Coordinator(CoordinatorForm {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                        name: content.name.clone(),
                        members: content.members.iter().map(|m| m.instance.clone()).collect(),
                        current: content.coordinator.clone(),
                    }),
                ),
            );
        }
        options.push(self.preview(
            self.text("uia_teams.archive", "Archive this team").into(),
            Change::ArchiveGroup {
                id: row.id.clone(),
                expected: row.revision.get(),
            },
            about.clone(),
        ));
        // Plan steps belong to the assistant that coordinates the team.
        if let Goal::Plan { revision, .. } = content.goal
            && content.coordinator == *self.own
        {
            let (group, plan_revision) = (row.id.clone(), revision);
            for (label, change) in [
                (
                    self.text("uia_teams.propose", "Suggest the ready plan steps"),
                    Change::ProposeSteps {
                        group: group.clone(),
                        plan_revision,
                    },
                ),
                (
                    self.text("uia_teams.link", "Attach finished results to the plan"),
                    Change::LinkEvidence {
                        group,
                        plan_revision,
                    },
                ),
            ] {
                if change.validate().is_ok() {
                    options.push(self.preview(label.into(), change, about.clone()));
                }
            }
        }
        options
    }

    fn grants(&self, rows: &[Grant], next: Option<u16>, group: Option<&str>) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        if rows.is_empty() {
            text.push(self.text("uia_teams.no_grants", "No grants.").into());
        }
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let mut head = format!(
                "{number} · {} · {} → {} · {}",
                row.team,
                self.assistant(&row.issuer),
                self.assistant(&row.recipient),
                kind(self.language, row.kind)
            );
            if row.revoked {
                head.push_str(" · ");
                head.push_str(self.text("uia_teams.revoked", "revoked"));
            }
            text.push(head);
            text.push(self.step(&row.project, &row.plan, row.plan_revision, &row.step));
            text.push(self.with(
                "uia_teams.grant_limits",
                "  At most: bytes {bytes}, tokens {tokens}, seconds {seconds}",
                &[
                    ("bytes", &self.number(row.max_bytes)),
                    ("tokens", &self.number(row.max_tokens)),
                    ("seconds", &self.number(row.wall_secs)),
                ],
            ));
            text.push(self.with(
                "uia_teams.expires_line",
                "  Valid until: {time}",
                &[("time", &row.expires_at.to_string())],
            ));
            if requestable(row, self.own, self.writable)
                && let Some(form) = RequestForm::new(row, self.checked)
            {
                options.push(self.draft(
                    self.with(
                        "uia_teams.request",
                        "Request a contribution with grant {number}",
                        &[("number", &number)],
                    ),
                    Form::Request(form),
                ));
            }
            if row.can_revoke {
                options.push(self.preview(
                    self.with(
                        "uia_teams.revoke",
                        "Revoke grant {number}",
                        &[("number", &number)],
                    ),
                    Change::RevokeGrant {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    format!(
                        "{} · {} → {} · {}",
                        row.team,
                        row.issuer.as_str(),
                        row.recipient.as_str(),
                        row.step
                    ),
                ));
            }
        }
        let group = group.map(str::to_owned);
        options.extend(self.more(next, |offset| Call::Grants { group, offset }));
        options.push(self.reload());
        (text, options)
    }

    fn step(&self, project: &str, plan: &str, revision: u64, step: &str) -> String {
        self.with(
            "uia_teams.step_line",
            "  Step {step} of plan {plan}, revision {revision}, project {project}",
            &[
                ("step", step),
                ("plan", plan),
                ("revision", &revision.to_string()),
                ("project", project),
            ],
        )
    }

    fn contribution(&self, row: &AssistantContribution) -> Vec<String> {
        let mut head = format!(
            "{} → {} · {} · {}",
            self.assistant(&row.issuer),
            self.assistant(&row.recipient),
            kind(self.language, row.kind),
            state(self.language, row.state)
        );
        if let Some(reason) = row.blocked {
            head.push_str(": ");
            head.push_str(blocked(self.language, reason));
        }
        let mut detail = format!("  {}", row.group.as_deref().unwrap_or("—"));
        if let Some(step) = &row.step {
            detail.push_str(" · ");
            detail.push_str(step);
        }
        detail.push_str(" · ");
        detail.push_str(self.stale(row.stale));
        let time = row.updated_at.map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |time| time.to_string(),
        );
        let time = self.with(
            "uia_teams.updated_line",
            "  Last change: {time}",
            &[("time", &time)],
        );
        vec![head, detail, time]
    }

    fn cancel(&self, label: String, row: &AssistantContribution) -> OptionRow {
        self.preview(
            label,
            Change::CancelContribution {
                id: row.id.clone(),
                expected: row.revision.get(),
            },
            format!("{} → {}", row.issuer.as_str(), row.recipient.as_str()),
        )
    }

    fn contributions(
        &self,
        rows: &[AssistantContribution],
        next: Option<u16>,
        group: Option<&str>,
    ) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        if rows.is_empty() {
            let none = self.text("uia_teams.no_contributions", "No contributions.");
            text.push(none.into());
        }
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let mut lines = self.contribution(row);
            lines[0].insert_str(0, &format!("{number} · "));
            text.extend(lines);
            options.push(self.call(
                self.with(
                    "uia_teams.open_receipt",
                    "Open contribution {number}",
                    &[("number", &number)],
                ),
                Call::Receipt {
                    contribution: row.id.clone(),
                },
                None,
            ));
            if row.can_cancel {
                let label = self.with(
                    "uia_teams.cancel",
                    "Cancel contribution {number}",
                    &[("number", &number)],
                );
                options.push(self.cancel(label, row));
            }
        }
        let group = group.map(str::to_owned);
        options.extend(self.more(next, |offset| Call::Contributions { group, offset }));
        options.push(self.reload());
        (text, options)
    }

    fn receipt(&self, receipt: &AssistantContributionReceipt) -> Shown {
        let row = &receipt.contribution;
        let mut text = self.contribution(row);
        text.push(self.used(receipt.tokens, receipt.wall_secs));
        if let Some(output) = &receipt.output {
            text.push(
                self.text(
                    "uia_teams.unverified",
                    "Unverified output of another assistant:",
                )
                .into(),
            );
            listed(
                &mut text,
                self.text("uia_teams.findings", "Findings"),
                &output.findings,
            );
            listed(
                &mut text,
                self.text("uia_teams.limitations", "Limitations"),
                &output.limitations,
            );
            listed(
                &mut text,
                self.text("uia_teams.questions", "Open questions"),
                &output.open_questions,
            );
            let checks: Vec<_> = output
                .checks
                .iter()
                .map(|check| {
                    let result = outcome(self.language, check.outcome);
                    match &check.note {
                        Some(note) => format!("{}: {result}\n{note}", check.criterion),
                        None => format!("{}: {result}", check.criterion),
                    }
                })
                .collect();
            listed(
                &mut text,
                self.text("uia_teams.checks", "Checks by that assistant"),
                &checks,
            );
        } else {
            // No text is not the same as an empty result.
            let none = self.text("uia_teams.no_output", "There is no result text to show.");
            text.push(none.into());
        }
        let mut options = Vec::new();
        if row.can_cancel {
            let label = self.text("uia_teams.cancel_this", "Cancel this contribution");
            options.push(self.cancel(label.into(), row));
        }
        options.push(self.reload());
        (text, options)
    }

    fn proposals(
        &self,
        rows: &[AssistantStepProposal],
        next: Option<u16>,
        group: Option<&str>,
    ) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        text.push(if rows.is_empty() {
            self.text("uia_teams.no_proposals", "No suggested steps.").into()
        } else {
            self.text(
                "uia_teams.proposals_hint",
                "A suggestion starts nothing. It can only be approved over the assistant that coordinates the team.",
            )
            .to_owned()
        });
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            text.push(format!(
                "{number} · {} · {} · {}",
                row.group,
                self.assistant(&row.participant),
                kind(self.language, row.kind)
            ));
            text.push(self.step(&row.project, &row.plan, row.plan_revision, &row.step));
            let state = if row.contribution.is_some() {
                self.text("uia_teams.proposal_used", "Approved already")
            } else if let Some(reason) = row.blocked {
                blocked(self.language, reason)
            } else {
                self.stale(row.stale)
            };
            text.push(format!("  {state}"));
            if row.contribution.is_none() && row.grant.is_none() {
                let missing = self.text(
                    "uia_teams.proposal_no_grant",
                    "No grant covers this step, so it cannot be approved.",
                );
                text.push(format!("  {missing}"));
            }
            text.extend(self.spec(&row.spec));
            if approvable(row, self.writable)
                && let Some(change) = row.approval()
            {
                options.push(self.preview(
                    self.with(
                        "uia_teams.approve",
                        "Approve suggested step {number}",
                        &[("number", &number)],
                    ),
                    change,
                    format!("{} · {}", row.plan, row.step),
                ));
            }
        }
        let group = group.map(str::to_owned);
        options.extend(self.more(next, |offset| Call::Proposals { group, offset }));
        options.push(self.reload());
        (text, options)
    }

    fn evidence(
        &self,
        rows: &[AssistantStepEvidence],
        next: Option<u16>,
        group: Option<&str>,
    ) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        text.push(if rows.is_empty() {
            self.text("uia_teams.no_evidence", "No results for plan steps.")
                .into()
        } else {
            self.text(
                "uia_teams.evidence_hint",
                "A result is unverified and never completes its plan step.",
            )
            .to_owned()
        });
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let group = row.group.as_deref().unwrap_or("—");
            text.push(format!("{number} · {group} · {}", row.work));
            text.push(self.step(&row.project, &row.plan, row.plan_revision, &row.step));
            let linked = match row.linked {
                Some(true) => self.text("uia_teams.linked", "Attached to the plan"),
                Some(false) => self.text("uia_teams.not_linked", "Not attached to the plan"),
                None => self.text("uia_teams.linked_unknown", "The plan could not be read"),
            };
            text.push(format!("  {linked} · {}", self.stale(row.stale)));
            text.push(self.with(
                "uia_teams.result_line",
                "  Result: {digest}",
                &[("digest", &row.result.to_string())],
            ));
            options.push(self.call(
                self.with(
                    "uia_teams.open_result",
                    "Open the contribution of result {number}",
                    &[("number", &number)],
                ),
                Call::Receipt {
                    contribution: row.contribution.clone(),
                },
                None,
            ));
        }
        let group = group.map(str::to_owned);
        options.extend(self.more(next, |offset| Call::Evidence { group, offset }));
        options.push(self.reload());
        (text, options)
    }

    fn spec(&self, spec: &AssistantContributionSpec) -> Vec<String> {
        let mut rows = vec![format!("{}:", field(self.language, Field::Brief))];
        indented(&mut rows, &spec.brief);
        listed(
            &mut rows,
            &format!("{}:", field(self.language, Field::Criteria)),
            &spec.criteria,
        );
        let works: Vec<_> = spec.dependencies.iter().map(ToString::to_string).collect();
        listed(
            &mut rows,
            &format!("{}:", field(self.language, Field::Dependencies)),
            &works,
        );
        rows.push(self.with(
            "uia_teams.limits_line",
            "  At most: tokens {tokens}, seconds {seconds}",
            &[
                ("tokens", &spec.max_tokens.to_string()),
                ("seconds", &spec.wall_secs.to_string()),
            ],
        ));
        rows.push(self.deadline(spec.deadline));
        rows
    }

    /// The whole change in words, never only its name.
    fn describe(&self, change: &Change) -> Vec<String> {
        let revision = |expected: &u64| expected.to_string();
        match change {
            Change::CreateGroup { id, content } => {
                let mut rows =
                    vec![self.with("uia_teams.do_create", "Create team {id}", &[("id", id)])];
                rows.extend(self.content(content));
                rows
            }
            Change::UpdateGroup {
                id,
                expected,
                content,
            } => {
                let mut rows = vec![self.with(
                    "uia_teams.do_update",
                    "Replace the content of team {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                )];
                rows.extend(self.content(content));
                rows
            }
            Change::ReassignCoordinator {
                id,
                expected,
                coordinator,
            } => vec![self.with(
                "uia_teams.do_reassign",
                "{member} coordinates team {id}, revision {revision}",
                &[
                    ("member", &self.assistant(coordinator)),
                    ("id", id),
                    ("revision", &revision(expected)),
                ],
            )],
            Change::ArchiveGroup { id, expected } => vec![
                self.with(
                    "uia_teams.do_archive",
                    "Archive team {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                ),
                self.text(
                    "uia_teams.archive_hint",
                    "An archived team stays readable and cannot be changed again.",
                )
                .into(),
            ],
            Change::RevokeGrant { id, expected } => vec![self.with(
                "uia_teams.do_revoke",
                "Revoke grant {id}, revision {revision}",
                &[("id", id), ("revision", &revision(expected))],
            )],
            Change::CancelContribution { id, expected } => vec![
                self.with(
                    "uia_teams.do_cancel",
                    "Cancel contribution {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                ),
                self.text(
                    "uia_teams.cancel_hint",
                    "A cancellation can come too late. The answer shows the state that was reached.",
                )
                .into(),
            ],
            Change::RequestContribution {
                request_id,
                group,
                grant,
                grant_revision,
                recipient,
                kind: asked,
                spec,
            } => {
                let mut rows = vec![
                    self.with(
                        "uia_teams.do_request",
                        "Request a contribution from {member} in team {id}: {kind}",
                        &[
                            ("member", &self.assistant(recipient)),
                            ("id", group),
                            ("kind", kind(self.language, *asked)),
                        ],
                    ),
                    self.with(
                        "uia_teams.request_grant",
                        "  Grant {id}, revision {revision}",
                        &[("id", grant), ("revision", &grant_revision.to_string())],
                    ),
                    self.with(
                        "uia_teams.request_id",
                        "  Request {id}",
                        &[("id", request_id)],
                    ),
                ];
                rows.extend(self.spec(spec));
                rows
            }
            Change::ProposeSteps {
                group,
                plan_revision,
            } => vec![
                self.with(
                    "uia_teams.do_propose",
                    "Suggest the ready steps of plan revision {revision} to team {id}",
                    &[("id", group), ("revision", &revision(plan_revision))],
                ),
                self.text(
                    "uia_teams.propose_hint",
                    "This only creates suggestions, neither grants nor work.",
                )
                .into(),
            ],
            Change::LinkEvidence {
                group,
                plan_revision,
            } => vec![
                self.with(
                    "uia_teams.do_link",
                    "Attach the finished results of plan revision {revision} from team {id}",
                    &[("id", group), ("revision", &revision(plan_revision))],
                ),
                self.text(
                    "uia_teams.link_hint",
                    "This raises the plan revision and ends its open grants. No step changes its status.",
                )
                .into(),
            ],
        }
    }

    /// Everything that the one confirmation covers.
    fn summary(
        &self,
        change: &Change,
        about: Option<&str>,
        shared: &[AssistantSharedItem],
        invalidated: u16,
        review_until: Timestamp,
    ) -> Vec<String> {
        let mut rows = self.describe(change);
        if let Some(about) = about.filter(|about| !about.is_empty()) {
            rows.insert(1, format!("  {about}"));
        }
        if matches!(change, Change::RequestContribution { .. }) {
            if shared.is_empty() {
                let none = self.text("uia_teams.shares_nothing", "No content is shared.");
                rows.push(none.into());
            } else {
                let heading = self.text(
                    "uia_teams.shares",
                    "The recipient can then read this content:",
                );
                rows.push(heading.into());
            }
            for item in shared {
                rows.push(match item.bytes {
                    Some(bytes) => self.with(
                        "uia_teams.shared_item",
                        "  {digest}, {bytes} bytes",
                        &[
                            ("digest", &item.digest.to_string()),
                            ("bytes", &bytes.to_string()),
                        ],
                    ),
                    None => self.with(
                        "uia_teams.shared_unknown",
                        "  {digest}, size unknown",
                        &[("digest", &item.digest.to_string())],
                    ),
                });
            }
        }
        if invalidated > 0 {
            rows.push(self.with(
                "uia_teams.invalidated",
                "Open suggestions that become void: {count}",
                &[("count", &invalidated.to_string())],
            ));
        }
        rows.push(self.with(
            "uia_teams.review_until",
            "This review ends at {time}",
            &[("time", &review_until.to_string())],
        ));
        rows
    }

    /// The answer to a preview or change that is not a review.
    fn answered(&self, result: &Outcome) -> Option<Vec<String>> {
        let saved = |replay: &bool| {
            if *replay {
                self.text(
                    "uia_teams.replay",
                    "This was already done. Nothing changed again.",
                )
                .to_owned()
            } else {
                self.text("uia_teams.saved", "Saved.").to_owned()
            }
        };
        Some(match result {
            Outcome::GroupSaved { group, replay } => {
                let mut rows = vec![saved(replay)];
                rows.extend(self.group(group));
                rows
            }
            Outcome::GrantRevoked { grant, replay } => vec![
                saved(replay),
                self.with(
                    "uia_teams.grant_revoked",
                    "Grant {id} is revoked.",
                    &[("id", &grant.id)],
                ),
            ],
            Outcome::ContributionSaved {
                contribution,
                replay,
            } => {
                let mut rows = vec![saved(replay)];
                rows.extend(self.contribution(contribution));
                rows
            }
            Outcome::StepsProposed { proposals, .. } => vec![self.with(
                "uia_teams.steps_proposed",
                "Open suggestions for this plan revision: {count}",
                &[("count", &proposals.to_string())],
            )],
            Outcome::EvidenceLinked {
                plan_revision,
                linked,
                ..
            } => vec![self.with(
                "uia_teams.evidence_linked",
                "Results attached: {count}. The plan is now at revision {revision}.",
                &[
                    ("count", &linked.to_string()),
                    ("revision", &plan_revision.to_string()),
                ],
            )],
            Outcome::Conflict {
                current_revision: Some(revision),
            } => vec![self.with(
                "uia_teams.conflict",
                "Not changed. The entry is now at revision {revision}. Read it again.",
                &[("revision", &revision.to_string())],
            )],
            Outcome::Conflict {
                current_revision: None,
            } => vec![
                self.text("uia_teams.gone", "Not changed. The entry no longer exists.")
                    .into(),
            ],
            Outcome::Protected {} => vec![
                self.text(
                    "uia_teams.protected",
                    "Not changed. The server does not allow this change. Check members, deadlines, budget, the grant and its exact content.",
                )
                .into(),
            ],
            Outcome::Groups { .. }
            | Outcome::Grants { .. }
            | Outcome::Contributions { .. }
            | Outcome::Receipt { .. }
            | Outcome::Proposals { .. }
            | Outcome::Evidence { .. }
            | Outcome::Review { .. } => return None,
        })
    }

    fn input(&self, form: &Form, entry: Field) -> OptionRow {
        let input = Input::new(form.clone(), entry, self.review.to_owned());
        OptionRow {
            label: self.with(
                "uia_teams.enter",
                "Enter: {field}",
                &[("field", field(self.language, entry))],
            ),
            command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Teams(input))),
            confirmation: None,
        }
    }

    /// The preview is offered only for a complete draft.
    fn check(&self, form: &Form, ready: bool, text: &mut Vec<String>) -> Option<OptionRow> {
        if !ready {
            let missing = self.text(
                "uia_teams.incomplete",
                "Entries are missing or do not fit yet.",
            );
            text.push(missing.into());
            return None;
        }
        Some(offer(
            self.text("uia_teams.check", "Check this change").into(),
            Action::Form {
                form: Box::new(form.clone()),
                review: self.review.to_owned(),
                check: true,
            },
        ))
    }

    fn lifetime(&self, deadline: Option<Timestamp>) -> String {
        let time = deadline.map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |time| time.to_string(),
        );
        self.with(
            "uia_teams.turn_deadline",
            "Change the deadline: {time}",
            &[("time", &time)],
        )
    }

    /// `known` are the assistants on this server, only read to add a member.
    fn group_form(&self, form: &GroupForm, ready: bool, known: &[Snapshot]) -> Shown {
        let whole = Form::Group(form.clone());
        if form.adding {
            let mut options: Vec<_> = known
                .iter()
                .filter(|row| {
                    let id = &row.instance.key.instance_id;
                    form.may_add() && !form.members.iter().any(|member| member.instance == *id)
                })
                .map(|row| {
                    let id = &row.instance.key.instance_id;
                    self.draft(
                        format!("{} ({})", row.display_name, id.as_str()),
                        Form::Group(form.clone().add(id.clone())),
                    )
                })
                .collect();
            let text = if options.is_empty() {
                self.text("uia_teams.no_member", "No further assistant is available.")
            } else {
                self.text("uia_teams.pick_member", "Which assistant joins the team?")
            };
            let mut back = form.clone();
            back.adding = false;
            options.push(self.draft(
                self.text("uia_teams.back_form", "Back to the draft").into(),
                Form::Group(back),
            ));
            return (vec![text.into()], options);
        }
        let mut text = Vec::new();
        text.push(match form.expected {
            Some(revision) => self.with(
                "uia_teams.form_edit",
                "Draft for team {id}, revision {revision}. Nothing is saved yet.",
                &[("id", &form.id), ("revision", &revision.to_string())],
            ),
            None => self
                .text(
                    "uia_teams.form_new",
                    "Draft for a new team. Nothing is saved yet.",
                )
                .into(),
        });
        let goal = match form.goal {
            Goal::Text { .. } => Field::Goal,
            Goal::Plan { .. } => Field::Plan,
        };
        let mut fields = vec![Field::Name, goal, Field::Tokens, Field::Time];
        if form.expected.is_none() {
            fields.insert(0, Field::Id);
        }
        self.values(&whole, &fields, &mut text);
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        options.extend(fields.iter().map(|entry| self.input(&whole, *entry)));
        options.push(
            self.draft(
                match form.goal {
                    Goal::Text { .. } => self.text("uia_teams.goal_to_plan", "Use a plan as goal"),
                    Goal::Plan { .. } => self.text("uia_teams.goal_to_text", "Use a text as goal"),
                }
                .into(),
                Form::Group(form.clone().turn_goal()),
            ),
        );
        options.push(self.draft(
            self.lifetime(form.deadline()),
            Form::Group(form.clone().turn_deadline()),
        ));
        for (at, member) in form.members.iter().enumerate() {
            let name = self.assistant(&member.instance);
            let mut line = self.with(
                "uia_teams.member_line",
                "  Member: {member} · {role}",
                &[
                    ("member", &name),
                    ("role", role(self.language, member.role)),
                ],
            );
            if form.coordinator.as_ref() == Some(&member.instance) {
                line.push_str(" · ");
                line.push_str(self.text("uia_teams.coordinator", "Coordinates"));
            }
            text.push(line);
            options.push(self.draft(
                self.with(
                    "uia_teams.turn_role",
                    "Change the role of {member}",
                    &[("member", &name)],
                ),
                Form::Group(form.clone().turn_role(at)),
            ));
            if form.may_remove(at) {
                options.push(self.draft(
                    self.with(
                        "uia_teams.remove_member",
                        "Remove {member} from the draft",
                        &[("member", &name)],
                    ),
                    Form::Group(form.clone().remove(at)),
                ));
            }
        }
        if form.may_add() {
            let mut adding = form.clone();
            adding.adding = true;
            options.push(self.draft(
                self.text("uia_teams.add_member", "Add a member").into(),
                Form::Group(adding),
            ));
        }
        if form.expected.is_none() && form.members.len() > 1 {
            options.push(
                self.draft(
                    self.text("uia_teams.turn_coordinator", "Next member coordinates")
                        .into(),
                    Form::Group(form.clone().turn_coordinator()),
                ),
            );
        }
        text.push(
            self.text("uia_teams.no_right", "Membership grants no right.")
                .into(),
        );
        options.push(self.discard());
        (text, options)
    }

    fn values(&self, form: &Form, fields: &[Field], text: &mut Vec<String>) {
        for entry in fields {
            let value = form.value(*entry);
            let name = field(self.language, *entry);
            if value.is_empty() {
                text.push(format!("{name}: —"));
            } else if value.contains('\n') {
                text.push(format!("{name}:"));
                indented(text, &value);
            } else {
                text.push(format!("{name}: {value}"));
            }
        }
    }

    fn discard(&self) -> OptionRow {
        let label = self.text("uia_teams.discard", "Discard the draft");
        offer(label.into(), Action::Open)
    }

    fn request_form(&self, form: &RequestForm, ready: bool) -> Shown {
        const FIELDS: [Field; 6] = [
            Field::Brief,
            Field::Criteria,
            Field::Dependencies,
            Field::Artifacts,
            Field::Tokens,
            Field::Time,
        ];
        let whole = Form::Request(form.clone());
        let mut text = vec![
            self.with(
                "uia_teams.form_request",
                "Draft for a contribution from {member} in team {id}: {kind}. Nothing is sent yet.",
                &[
                    ("member", &self.assistant(&form.recipient)),
                    ("id", &form.group),
                    ("kind", kind(self.language, form.kind)),
                ],
            ),
            self.with(
                "uia_teams.grant_maximum",
                "The grant allows at most: tokens {tokens}, seconds {seconds}",
                &[
                    ("tokens", &self.number(form.token_limit)),
                    ("seconds", &self.number(form.wall_limit)),
                ],
            ),
        ];
        self.values(&whole, &FIELDS, &mut text);
        text.push(
            self.text(
                "uia_teams.artifacts_hint",
                "List exactly the content that the grant approves. The server refuses any other list.",
            )
            .into(),
        );
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        options.extend(FIELDS.map(|entry| self.input(&whole, entry)));
        options.push(self.draft(
            self.lifetime(form.deadline()),
            Form::Request(form.clone().turn_deadline()),
        ));
        options.push(self.discard());
        (text, options)
    }

    fn coordinators(&self, form: &CoordinatorForm) -> Shown {
        let text = self.with(
            "uia_teams.pick_coordinator",
            "Who coordinates team {id}? So far: {member}",
            &[("id", &form.id), ("member", &self.assistant(&form.current))],
        );
        let others = form
            .members
            .iter()
            .filter(|member| **member != form.current);
        let mut options: Vec<_> = others
            .map(|member| {
                self.preview(
                    self.assistant(member),
                    Change::ReassignCoordinator {
                        id: form.id.clone(),
                        expected: form.expected,
                        coordinator: member.clone(),
                    },
                    form.name.clone(),
                )
            })
            .collect();
        options.push(self.discard());
        (vec![text], options)
    }
}

/// Only the issuer itself can use a live grant of an existing team.
fn requestable(row: &Grant, own: &AssistantInstanceId, writable: bool) -> bool {
    writable
        && row.group.is_some()
        && !row.revoked
        && row.kind != Kind::VerifyArtifact
        && row.issuer == *own
}

/// The host still checks the coordinating assistant and the whole grant.
fn approvable(row: &AssistantStepProposal, writable: bool) -> bool {
    writable
        && row.contribution.is_none()
        && row.blocked == Some(AssistantBlockedReason::AwaitingApproval)
}

impl Chat {
    /// Every expected refusal is a page. An error retires the selection.
    async fn teams(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        match action {
            Action::Open => {
                let action = Call::Groups {
                    archived: false,
                    offset: 0,
                };
                self.teams_call(action, None, None, None).await
            }
            Action::Call {
                action,
                review,
                about,
                until,
            } => self.teams_call(*action, review, about, until).await,
            Action::Show {
                team,
                writable,
                checked,
                review,
            } => {
                self.teams_reviewed(&review)?;
                let own = self.teams_own()?;
                let shown = self
                    .teams_context(&own, &review, writable, checked)
                    .team(&team);
                self.teams_page(json!({ "status": "team", "team": team }), shown)
            }
            Action::Form {
                form,
                review,
                check,
            } => {
                self.teams_reviewed(&review)?;
                let change = change(&form)?;
                if let Some(change) = change.clone().filter(|_| check) {
                    let action = Call::Preview { change };
                    return self.teams_call(action, Some(review), None, None).await;
                }
                self.teams_form(&form, &review, change.is_some()).await
            }
        }
    }

    fn teams_own(&self) -> Result<AssistantInstanceId, String> {
        Ok(self.selected()?.instance.key.instance_id.clone())
    }

    fn teams_context<'a>(
        &self,
        own: &'a AssistantInstanceId,
        review: &'a str,
        writable: bool,
        checked: Timestamp,
    ) -> Context<'a> {
        Context {
            language: self.language,
            own,
            review,
            writable,
            checked,
        }
    }

    /// A page of another selection, grant or server never continues.
    fn teams_reviewed(&self, review: &str) -> Result<NonZeroU64, String> {
        let selection = selection_review(self.selected()?)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        reviewed(review, self.store.binding(), &selection, grant)
    }

    fn teams_page(&self, json: serde_json::Value, shown: Shown) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json)?;
        report.view.rows.extend(shown.0);
        report.view.options.extend(shown.1);
        Ok(report)
    }

    /// A draft keeps the permission time and sends nothing.
    async fn teams_form(&self, form: &Form, review: &str, ready: bool) -> Result<Report, String> {
        let known = match form {
            Form::Group(form) if form.adding => self.directory().await?,
            _ => Vec::new(),
        };
        let own = self.teams_own()?;
        // Drafts count from the time of their own page.
        let context = self.teams_context(&own, review, true, Timestamp::UNIX_EPOCH);
        let shown = match form {
            Form::Group(form) => context.group_form(form, ready, &known),
            Form::Request(form) => context.request_form(form, ready),
            Form::Coordinator(form) => context.coordinators(form),
        };
        self.teams_page(json!({ "status": "draft" }), shown)
    }

    /// One request. A lost change is reported as unconfirmed and never
    /// repeated.
    async fn teams_send(
        &self,
        action: Call,
        review: Option<&str>,
        until: Option<Instant>,
    ) -> Result<Answer, String> {
        let sharing_revision = review
            .map(|review| self.teams_reviewed(review))
            .transpose()?;
        let selected = self.selected()?;
        let selection = selection_review(selected)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = AssistantCooperationRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            action,
        };
        // A further page, preview or change without a token ends here.
        request.validate().map_err(|_| CHANGED)?;
        let writes = request.action.writes();
        let failure = if writes {
            self.label(
                "personal.review_lost",
                "Change unconfirmed. Reopen the current status before any retry.",
            )
        } else {
            UNAVAILABLE
        };
        self.verify().await?;
        let start = Instant::now();
        let lease = self.valid_until.ok_or(CHANGED)?;
        let deadline = until.map_or(lease, |until| until.min(lease));
        if start >= deadline || (writes && until.is_none()) {
            return Err(CHANGED.into());
        }
        let call = self.client.cooperation_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                let refused = refusal(&error, sharing_revision.is_some()).ok_or(failure)?;
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            _ => return Err(failure.into()),
        };
        self.verify().await.map_err(|_| failure)?;
        self.require_grant(reply.grant_revision)
            .map_err(|_| failure)?;
        reply.validate_for(&request).map_err(|_| failure)?;
        projection_deadline(start, reply.checked_at, reply.expires_at).map_err(|_| failure)?;
        let review = token(
            self.store.binding(),
            &selection,
            grant,
            reply.sharing_revision,
        )
        .map_err(|_| failure)?;
        Ok(Answer::Reply(Box::new(reply), start, review))
    }

    async fn teams_call(
        &mut self,
        action: Call,
        review: Option<String>,
        about: Option<String>,
        until: Option<Instant>,
    ) -> Result<Report, String> {
        let answer = self
            .teams_send(action.clone(), review.as_deref(), until)
            .await?;
        let (reply, start, review) = match answer {
            Answer::Reply(reply, start, review) => (*reply, start, review),
            Answer::Refused(refusal) => return self.teams_refused(&refusal),
        };
        // Only pages with host data shorten the view.
        let end = match &reply.result {
            Outcome::Review { review_until, .. } => reply.expires_at.min(*review_until),
            _ => reply.expires_at,
        };
        let until = projection_deadline(start, reply.checked_at, end)?;
        let until = self.valid_until.map_or(until, |lease| lease.min(until));
        self.valid_until = Some(until);
        let own = self.teams_own()?;
        let context = self.teams_context(&own, &review, reply.writable, reply.checked_at);
        let mut shown =
            teams_shown(&context, &action, &reply.result, about, until).ok_or(UNAVAILABLE)?;
        if at_limit(&action, &reply.result) {
            shown.0.push(
                context
                    .text(
                        "uia_teams.limited",
                        "The list ends at its limit. Older entries may be missing.",
                    )
                    .into(),
            );
        }
        self.teams_page(
            json!({
                "sharing_revision": reply.sharing_revision,
                "grant_revision": reply.grant_revision, "checked_at": reply.checked_at,
                "expires_at": reply.expires_at, "writable": reply.writable,
                "snapshot": reply.snapshot, "review": review, "result": reply.result,
            }),
            shown,
        )
    }

    fn teams_refused(&self, refusal: &Refusal) -> Result<Report, String> {
        let again = OptionRow {
            label: self
                .label("uia_teams.reload", "Read the teams again")
                .into(),
            command: Command::Domain(Domain::Teams(Action::Open)),
            confirmation: None,
        };
        let (status, rows) = match refusal {
            Refusal::NotOffered => (
                "not_offered",
                vec![
                    self.label(
                        "uia_teams.not_offered",
                        "This server does not offer teams to this device. It needs a current harw version and a running gateway.",
                    )
                    .into(),
                ],
            ),
            Refusal::Changed => (
                "changed",
                vec![
                    self.label(
                        "uia_teams.changed",
                        "The state has changed. Nothing was saved. Read the teams again.",
                    )
                    .into(),
                ],
            ),
            Refusal::NotShared => {
                let command = format!(
                    "harw uia team --device {} share --instance {} --access manage",
                    self.source.enrollment.local.node_id().as_str(),
                    self.selected()?.instance.key.instance_id.as_str()
                );
                (
                    "not_shared",
                    vec![
                        self.label(
                            "uia_teams.not_shared",
                            "This access is not released for this device. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
                        )
                        .into(),
                        format!("  {command}"),
                        format!("  {command} --confirm CODE"),
                        self.label(
                            "uia_teams.share_modes",
                            "With “read” instead of “manage” this device can only view the teams.",
                        )
                        .into(),
                    ],
                )
            }
        };
        self.teams_page(json!({ "status": status }), (rows, vec![again]))
    }
}

/// The page for one reply. None if the reply does not answer the request.
fn teams_shown(
    context: &Context<'_>,
    action: &Call,
    result: &Outcome,
    about: Option<String>,
    until: Instant,
) -> Option<Shown> {
    Some(match (action, result) {
        (Call::Groups { archived, .. }, Outcome::Groups { rows, next_offset }) => {
            context.groups(rows, *next_offset, *archived)
        }
        (Call::Grants { group, .. }, Outcome::Grants { rows, next_offset }) => {
            context.grants(rows, *next_offset, group.as_deref())
        }
        (Call::Contributions { group, .. }, Outcome::Contributions { rows, next_offset }) => {
            context.contributions(rows, *next_offset, group.as_deref())
        }
        (Call::Proposals { group, .. }, Outcome::Proposals { rows, next_offset }) => {
            context.proposals(rows, *next_offset, group.as_deref())
        }
        (Call::Evidence { group, .. }, Outcome::Evidence { rows, next_offset }) => {
            context.evidence(rows, *next_offset, group.as_deref())
        }
        (Call::Receipt { .. }, Outcome::Receipt { receipt }) => context.receipt(receipt),
        (
            Call::Preview { change },
            Outcome::Review {
                review,
                review_until,
                shared,
                invalidated,
            },
        ) => {
            let summary = context.summary(
                change,
                about.as_deref(),
                shared,
                *invalidated,
                *review_until,
            );
            let apply = OptionRow {
                label: context
                    .text("uia_teams.apply", "Carry out this change")
                    .into(),
                confirmation: Some(summary.join("\n")),
                command: Command::Domain(Domain::Teams(Action::Call {
                    action: Box::new(Call::Apply {
                        change: change.clone(),
                        review: review.clone(),
                        review_until: *review_until,
                    }),
                    review: Some(context.review.to_owned()),
                    about,
                    until: Some(until),
                })),
            };
            (summary, vec![apply, context.discard()])
        }
        (Call::Preview { .. } | Call::Apply { .. }, result) => {
            (context.answered(result)?, vec![context.reload()])
        }
        _ => return None,
    })
}

/// A full listing may leave out older rows without saying so.
fn at_limit(action: &Call, result: &Outcome) -> bool {
    let (offset, rows, next) = match (action, result) {
        (Call::Groups { offset, .. }, Outcome::Groups { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        (Call::Grants { offset, .. }, Outcome::Grants { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        (Call::Contributions { offset, .. }, Outcome::Contributions { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        (Call::Proposals { offset, .. }, Outcome::Proposals { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        (Call::Evidence { offset, .. }, Outcome::Evidence { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        _ => return false,
    };
    next.is_none() && usize::from(*offset) + rows >= usize::from(ASSISTANT_COOPERATION_ROWS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::AssistantContributionState as State;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn id(text: &str) -> TestResult<AssistantInstanceId> {
        Ok(AssistantInstanceId::parse(text)?)
    }

    fn context<'a>(own: &'a AssistantInstanceId, writable: bool) -> Context<'a> {
        Context {
            language: UiLanguage::English,
            own,
            review: "7.token",
            writable,
            checked: Timestamp::UNIX_EPOCH,
        }
    }

    fn grant(writable: bool) -> TestResult<Grant> {
        Ok(serde_json::from_value(json!({
            "id": "ab".repeat(32), "revision": 3, "team": "travel", "group": "travel",
            "issuer": "one", "recipient": "two", "kind": "analysis", "project": "p",
            "plan": "plan", "plan_revision": 2, "step": "step", "max_tokens": 500,
            "wall_secs": 60, "expires_at": Timestamp::from_second(1_000)?,
            "revoked": false, "can_revoke": writable
        }))?)
    }

    fn contribution(can_cancel: bool) -> TestResult<AssistantContribution> {
        Ok(serde_json::from_value(json!({
            "id": "cd".repeat(32), "revision": 4, "issuer": "one", "recipient": "two",
            "kind": "analysis", "state": "running", "can_cancel": can_cancel
        }))?)
    }

    fn group(coordinator: &str) -> TestResult<Group> {
        Ok(serde_json::from_value(json!({
            "id": "travel", "revision": 5, "archived": false, "used_wall_secs": 0,
            "content": {
                "name": "Travel",
                "members": [
                    {"instance": "one", "role": "contributor"},
                    {"instance": "two", "role": "reviewer"}
                ],
                "coordinator": coordinator,
                "goal": {"kind": "plan", "project": "p", "plan": "plan", "revision": 2},
                "budget": {"max_tokens": 1000, "wall_secs": 600},
                "deadline": Timestamp::from_second(5_000)?
            }
        }))?)
    }

    /// The changes that these rows would preview.
    fn previews(options: Vec<OptionRow>) -> Vec<Change> {
        options
            .into_iter()
            .filter_map(|row| match row.command {
                Command::Domain(Domain::Teams(Action::Call { action, review, .. }))
                    if review.as_deref() == Some("7.token") =>
                {
                    match *action {
                        Call::Preview { change } => Some(change),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect()
    }

    fn drafts(options: &[OptionRow]) -> usize {
        let forms = options.iter().filter(|row| {
            matches!(
                row.command,
                Command::Domain(Domain::Teams(Action::Form { .. }))
            )
        });
        forms.count()
    }

    #[test]
    fn a_token_of_another_grant_release_or_selection_is_refused() -> Result<(), String> {
        let (first, second) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let review = token("binding", "selection", first, first)?;
        assert_eq!(reviewed(&review, "binding", "selection", first)?, first);
        assert!(reviewed(&review, "binding", "selection", second).is_err());
        assert!(reviewed(&review, "binding", "other", first).is_err());
        assert!(reviewed(&review, "other", "selection", first).is_err());
        let digest = review.split_once('.').ok_or("no digest")?.1;
        assert!(reviewed(&format!("2.{digest}"), "binding", "selection", first).is_err());
        Ok(())
    }

    #[test]
    fn only_a_fresh_read_reports_a_missing_release() {
        for kind in [
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::AuthorityDenied,
        ] {
            let error = SdkError::RemoteCall(kind);
            assert!(matches!(refusal(&error, false), Some(Refusal::NotShared)));
            assert!(matches!(refusal(&error, true), Some(Refusal::Changed)));
        }
        let error = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert!(refusal(&error, false).is_none());
        assert!(refusal(&error, true).is_none());
    }

    #[test]
    fn a_grant_row_offers_only_what_the_host_and_the_issuer_allow() -> TestResult {
        let (one, two) = (id("one")?, id("two")?);
        let (text, options) = context(&one, true).grants(&[grant(true)?], None, None);
        assert_eq!(drafts(&options), 1);
        assert!(matches!(
            previews(options).as_slice(),
            [Change::RevokeGrant { expected: 3, .. }]
        ));
        // An unstated byte limit is unknown and not zero.
        assert!(text.iter().any(|row| row.contains("bytes unknown")));
        let (_, options) = context(&one, false).grants(&[grant(false)?], None, None);
        assert_eq!(drafts(&options), 0);
        assert!(previews(options).is_empty());
        let mut refused = vec![grant(true)?, grant(true)?, grant(true)?];
        refused[0].group = None;
        refused[1].revoked = true;
        refused[2].kind = Kind::VerifyArtifact;
        for row in &refused {
            assert!(!requestable(row, &one, true));
        }
        assert!(requestable(&grant(true)?, &one, true));
        assert!(!requestable(&grant(true)?, &two, true));
        Ok(())
    }

    #[test]
    fn a_contribution_is_cancelled_only_with_the_word_of_the_host() -> TestResult {
        let own = id("one")?;
        for can_cancel in [true, false] {
            let row = contribution(can_cancel)?;
            assert_eq!(row.state, State::Running);
            let (text, options) = context(&own, true).contributions(&[row], None, None);
            assert_eq!(previews(options).len(), usize::from(can_cancel));
            // An unread plan and an unknown time stay unknown.
            assert!(text.iter().any(|row| row.contains("Not compared")));
            assert!(text.iter().any(|row| row.contains("unknown")));
        }
        Ok(())
    }

    #[test]
    fn a_team_offers_exact_revisions_and_keeps_unknown_use_apart() -> TestResult {
        let (one, two) = (id("one")?, id("two")?);
        let team = group("one")?;
        let (text, options) = context(&one, true).team(&team);
        assert!(
            text.iter()
                .any(|row| row.contains("tokens unknown, seconds 0"))
        );
        assert_eq!(drafts(&options), 2);
        assert!(matches!(
            previews(options).as_slice(),
            [
                Change::ArchiveGroup { expected: 5, .. },
                Change::ProposeSteps {
                    plan_revision: 2,
                    ..
                },
                Change::LinkEvidence {
                    plan_revision: 2,
                    ..
                },
            ]
        ));
        // Plan steps are left to the coordinating assistant.
        let (_, options) = context(&two, true).team(&team);
        assert_eq!(previews(options).len(), 1);
        let mut archived = team.clone();
        archived.archived = true;
        for (context, team) in [
            (context(&one, false), &team),
            (context(&one, true), &archived),
        ] {
            let (_, options) = context.team(team);
            assert_eq!(drafts(&options), 0);
            assert!(previews(options).is_empty());
        }
        Ok(())
    }

    fn request(brief: &str) -> TestResult<Form> {
        let form = RequestForm::new(&grant(true)?, Timestamp::UNIX_EPOCH).ok_or("grant")?;
        let form = Form::Request(form);
        Ok(form.with(Field::Brief, brief).ok_or("brief")?)
    }

    #[test]
    fn the_same_request_keeps_its_id() -> TestResult {
        let asked = |brief| -> TestResult<String> {
            match change(&request(brief)?)?.ok_or("complete")? {
                Change::RequestContribution {
                    request_id,
                    grant_revision,
                    ..
                } if grant_revision.get() == 3 => Ok(request_id),
                _ => Err("request".into()),
            }
        };
        let first = asked("Compare both routes")?;
        assert_eq!(first.len(), 64);
        assert_eq!(first, asked("Compare both routes")?);
        assert_ne!(first, asked("Compare three routes")?);
        let empty = RequestForm::new(&grant(true)?, Timestamp::UNIX_EPOCH).ok_or("grant")?;
        assert!(change(&Form::Request(empty))?.is_none());
        Ok(())
    }

    #[test]
    fn only_the_confirmed_review_row_applies_the_change() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let change = change(&request("Compare both routes")?)?.ok_or("change")?;
        let action = Call::Preview {
            change: change.clone(),
        };
        let review_until = Timestamp::from_second(60)?;
        let result = Outcome::Review {
            review: "ef".repeat(32),
            review_until,
            shared: Vec::new(),
            invalidated: 0,
        };
        let until = Instant::now();
        let (_, options) = teams_shown(&context, &action, &result, None, until).ok_or("review")?;
        let applies: Vec<_> = options
            .iter()
            .filter(|row| {
                matches!(&row.command,
                    Command::Domain(Domain::Teams(Action::Call { action, until: Some(end), .. }))
                        if *end == until && matches!(&**action,
                            Call::Apply { change: sent, review_until: sent_until, .. }
                                if *sent == change && *sent_until == review_until))
            })
            .collect();
        assert_eq!(applies.len(), 1);
        let summary = applies[0].confirmation.as_deref().ok_or("summary")?;
        assert!(summary.contains("Compare both routes") && summary.contains("No content"));
        assert!(!summary.contains("void"));
        // A page of a list never answers a preview.
        let list = Outcome::Groups {
            rows: Vec::new(),
            next_offset: None,
        };
        assert!(teams_shown(&context, &action, &list, None, until).is_none());
        Ok(())
    }

    #[test]
    fn a_missing_entry_differs_from_a_newer_one() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let answer = |current_revision| context.answered(&Outcome::Conflict { current_revision });
        let newer = answer(Some(9)).ok_or("newer")?;
        assert!(newer[0].contains('9'));
        assert_ne!(Some(newer), answer(None));
        Ok(())
    }
}
