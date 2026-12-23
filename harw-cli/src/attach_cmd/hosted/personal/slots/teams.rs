//! Teams that work with the assistant. Every page is one host read. A draft is
//! plain local data, and only a host preview makes one change confirmable. Only
//! the choice of finished results reads a list for a draft.
//! Nothing is sent twice, and texts of other assistants stay unverified data.

use std::{num::NonZeroU64, time::Instant};

use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantContributionResult, AssistantGrantPreview, AssistantRequestGrant,
    AssistantRequestMode, AssistantResultComparison, AssistantStepEvidence, AssistantStepProposal,
    AssistantTaskOutcome, AssistantWishState, AssistantWorkWish,
};
use harw_tui::{
    hosted::personal::{
        NoteEditor, OwnerEditor,
        slots::{
            Domain,
            teams::{
                Action, AskEnd, AskForm, CoordinatorForm, Field, Form, GRANT_RESULTS, GrantForm,
                GroupForm, Input, RequestForm, TaskForm, ask_refusal, blocked, field, kind,
                outcome, role, scope, state, title, wish_state,
            },
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::WorkId;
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
    /// Nothing can be compared with this contribution.
    NoComparison,
    /// The server is older than this function.
    Unsupported,
}

enum Answer {
    /// The reply, the start of the call and the token of the next page.
    Reply(Box<Reply>, Instant, String),
    Refused(Refusal),
    /// A new grant was sent, and its answer is lost. The host knows the same
    /// request again, so the owner can check it.
    Unconfirmed,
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

/// A result of a compared file has no task, and an answer can be gone.
fn incomparable(action: &Call, error: &SdkError) -> Option<Refusal> {
    matches!(
        (action, error),
        (
            Call::Compare { .. },
            SdkError::RemoteCall(RemoteCallErrorKind::NotFound)
        )
    )
    .then_some(Refusal::NoComparison)
}

/// An older host cannot read these calls and answers with a plain protocol
/// error. The same error on any other call says nothing of that kind, and after
/// a sent change it leaves the outcome open.
fn unsupported(error: &SdkError, action: &Call) -> Option<Refusal> {
    let newer = matches!(
        action,
        Call::Requests {
            ask_first: true,
            ..
        } | Call::Wishes { .. }
            | Call::Preview {
                change: Change::CreateGrant { .. }
                    | Change::AcceptWish { .. }
                    | Change::DeclineWish { .. }
                    | Change::AllowRequests {
                        ask_first: true,
                        ..
                    },
            }
    );
    (newer && matches!(error, SdkError::RemoteCall(RemoteCallErrorKind::Protocol)))
        .then_some(Refusal::Unsupported)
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
        Form::Task(form) => {
            let Some((recipients, task)) = form.task() else {
                return Ok(None);
            };
            Change::AssignTask {
                request_id: digest(&(
                    "harw.cli.personal.teams.task.v1",
                    &form.group,
                    form.kind,
                    &recipients,
                    &task,
                ))?,
                group: form.group.clone(),
                kind: form.kind,
                recipients,
                task: Box::new(task),
            }
        }
        Form::Ask(form) => {
            let (Some(to), Some(max_requests), Some(max_tokens), Some(end)) =
                (form.recipient(), form.requests(), form.tokens, form.end())
            else {
                return Ok(None);
            };
            let expires_at = match end {
                AskEnd::Withdrawn => None,
                AskEnd::At(time) => Some(time),
            };
            // A name is never used twice, not even after a withdrawal. With the
            // time of its page a later permission gets a new one.
            let name = digest(&(
                "harw.cli.personal.teams.ask.v1",
                form.checked(),
                &form.group,
                to,
                form.purpose,
                form.mode,
                form.ask_first,
                max_requests,
                max_tokens,
                expires_at,
            ))?;
            Change::AllowRequests {
                id: format!("ask-{}", &name[..32]),
                group: form.group.clone(),
                to: to.clone(),
                purpose: form.purpose,
                mode: form.mode,
                max_requests,
                max_tokens,
                expires_at,
                daily: form.mode == AssistantRequestMode::Standing && !form.ask_first,
                ask_first: form.ask_first,
            }
        }
        Form::Grant(form) => {
            let Some(mut grant) = form.terms(String::new()).filter(|_| form.picking.is_none())
            else {
                return Ok(None);
            };
            // One draft always names the same grant, also after a lost answer.
            // With the time of its page a later draft gets a new one.
            grant.request_id =
                digest(&("harw.cli.personal.teams.grant.v1", form.checked(), &grant))?;
            Change::CreateGrant {
                grant: Box::new(grant),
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
    /// Name of this device in a command for the server.
    device: &'a str,
}

type Shown = (Vec<String>, Vec<OptionRow>);

/// Lets this device change teams. The owner confirms it on the server.
fn manage_command(device: &str, own: &AssistantInstanceId) -> String {
    format!(
        "harw uia team --device {device} share --instance {} --access manage",
        own.as_str()
    )
}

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

    /// The permissions of every team, because the host lists them together.
    fn asks_open(&self) -> OptionRow {
        let label = self.text("uia_teams.asks_open", "Permissions to ask other assistants");
        let page = Call::Requests {
            offset: 0,
            ask_first: true,
        };
        self.call(label.into(), page, None)
    }

    /// The proposals of every team, because the host lists them together.
    fn wishes_open(&self) -> OptionRow {
        let label = self.text("uia_teams.wishes_open", "Proposals of assistants");
        self.call(label.into(), Call::Wishes { offset: 0 }, None)
    }

    fn grants_open(&self, group: &str) -> OptionRow {
        let label = self.text("uia_teams.open_grants", "Grants of this team");
        let page = Call::Grants {
            group: Some(group.to_owned()),
            offset: 0,
        };
        self.call(label.into(), page, None)
    }

    fn limited(&self) -> String {
        self.text(
            "uia_teams.limited",
            "The list ends at its limit. Older entries may be missing.",
        )
        .into()
    }

    fn asks_read_only(&self) -> [String; 2] {
        [
            self.text(
                "uia_teams.asks_read_only",
                "This device can only view. To allow or withdraw requests, run this on the server and confirm the preview:",
            )
            .into(),
            format!("  {}", manage_command(self.device, self.own)),
        ]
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
        options.push(self.asks_open());
        options.push(self.wishes_open());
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
        let mut text = self.group(row);
        let mut options = self.sections(Some(&row.id));
        options.push(self.asks_open());
        options.push(self.wishes_open());
        if self.writable && !row.archived {
            options.extend(self.team_changes(row));
        }
        if self.writable {
            match AskForm::new(row, self.own, self.checked) {
                Ok(form) => options.push(
                    self.draft(
                        self.text("uia_teams.asks_new", "Let this assistant ask another one")
                            .into(),
                        Form::Ask(form),
                    ),
                ),
                Err(reason) => text.push(ask_refusal(self.language, reason).into()),
            }
            // The same reasons as above also prevent a grant.
            if let Ok(form) = GrantForm::new(row, self.own, self.checked) {
                options.push(
                    self.draft(
                        self.text(
                            "uia_teams.grant_new",
                            "Create a grant for one piece of work",
                        )
                        .into(),
                        Form::Grant(form),
                    ),
                );
            }
        } else {
            text.extend(self.asks_read_only());
        }
        options.push(self.reload());
        (text, options)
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

    /// One grant. Without a plan step its technical plan names say nothing.
    fn grant(&self, row: &Grant) -> Vec<String> {
        let mut head = format!(
            "{} · {} → {} · {}",
            row.team,
            self.assistant(&row.issuer),
            self.assistant(&row.recipient),
            kind(self.language, row.kind)
        );
        if row.revoked {
            head.push_str(" · ");
            head.push_str(self.text("uia_teams.revoked", "revoked"));
        }
        vec![
            head,
            if row.has_step() {
                self.step(&row.project, &row.plan, row.plan_revision, &row.step)
            } else {
                self.stepless()
            },
            self.with(
                "uia_teams.grant_limits",
                "  At most: bytes {bytes}, tokens {tokens}, seconds {seconds}",
                &[
                    ("bytes", &self.number(row.max_bytes)),
                    ("tokens", &self.number(row.max_tokens)),
                    ("seconds", &self.number(row.wall_secs)),
                ],
            ),
            self.ask_end(Some(row.expires_at)),
        ]
    }

    fn stepless(&self) -> String {
        self.text("uia_teams.grant_free", "  Without a plan step")
            .into()
    }

    fn grants(&self, rows: &[Grant], next: Option<u16>, group: Option<&str>) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        if rows.is_empty() {
            text.push(self.text("uia_teams.no_grants", "No grants.").into());
        }
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let mut lines = self.grant(row);
            lines[0].insert_str(0, &format!("{number} · "));
            text.extend(lines);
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
                let mut about = format!(
                    "{} · {} → {}",
                    row.team,
                    row.issuer.as_str(),
                    row.recipient.as_str()
                );
                if row.has_step() {
                    about.push_str(" · ");
                    about.push_str(&row.step);
                }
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
                    about,
                ));
            }
        }
        let open: Vec<_> = rows
            .iter()
            .filter(|row| requestable(row, self.own, self.writable))
            .collect();
        for form in TaskForm::offers(&open, self.checked) {
            let label = self.with(
                "uia_teams.task_offer",
                "Give one task to several assistants: {kind}, grants: {count}",
                &[
                    ("kind", kind(self.language, form.kind)),
                    ("count", &form.parts.len().to_string()),
                ],
            );
            options.push(self.draft(label, Form::Task(form)));
        }
        let group = group.map(str::to_owned);
        options.extend(self.more(next, |offset| Call::Grants { group, offset }));
        options.push(self.reload());
        (text, options)
    }

    /// One permission as the host states it. An older one has no daily number.
    fn permission(&self, row: &AssistantRequestGrant) -> Vec<String> {
        let state = if row.revoked {
            self.text("uia_teams.asks_withdrawn", "withdrawn")
        } else if row.expires_at.is_some_and(|end| end <= self.checked) {
            self.text("uia_teams.asks_ended", "ended")
        } else {
            self.text("uia_teams.asks_given", "given")
        };
        let mut lines = vec![
            format!(
                "{} · {} → {} · {} · {state}",
                row.group,
                self.assistant(&row.from),
                self.assistant(&row.to),
                kind(self.language, row.purpose)
            ),
            self.with(
                "uia_teams.asks_name_line",
                "  Name: {id}, revision {revision}",
                &[("id", &row.id), ("revision", &row.revision.to_string())],
            ),
            self.ask_mode(row.mode, row.ask_first),
            self.with(
                "uia_teams.asks_used_line",
                "  Requests: {used} of at most {count}, tokens for each at most {tokens}",
                &[
                    ("used", &self.number(row.used.map(u64::from))),
                    ("count", &row.max_requests.to_string()),
                    ("tokens", &row.max_tokens.to_string()),
                ],
            ),
        ];
        if row.daily || row.ask_first {
            lines.push(
                self.text(
                    "uia_teams.asks_daily_line",
                    "  The number counts for any 24 hours",
                )
                .into(),
            );
        }
        lines.push(self.ask_end(row.expires_at));
        lines
    }

    fn ask_mode(&self, mode: AssistantRequestMode, ask_first: bool) -> String {
        self.with(
            "uia_teams.ask_mode",
            "  Scope: {mode}",
            &[("mode", scope(self.language, mode, ask_first))],
        )
    }

    fn ask_purpose(&self, purpose: Kind) -> String {
        self.with(
            "uia_teams.ask_purpose",
            "  Purpose: {kind}",
            &[("kind", kind(self.language, purpose))],
        )
    }

    fn ask_end(&self, end: Option<Timestamp>) -> String {
        end.map_or_else(
            || {
                self.text(
                    "uia_teams.asks_until_withdrawn",
                    "  Stands until you withdraw it",
                )
                .into()
            },
            |time| {
                self.with(
                    "uia_teams.expires_line",
                    "  Valid until: {time}",
                    &[("time", &time.to_string())],
                )
            },
        )
    }

    fn ask_grants(&self) -> String {
        self.text(
            "uia_teams.ask_grants",
            "Each request uses up one unused grant for these two assistants, this team and this purpose. Without one nothing can be asked.",
        )
        .into()
    }

    fn ask_daily(&self, count: &str) -> String {
        self.with(
            "uia_teams.ask_daily",
            "At most {count} requests in any 24 hours. No further grant is needed.",
            &[("count", count)],
        )
    }

    fn ask_wishes(&self, count: &str) -> String {
        self.with(
            "uia_teams.ask_wishes",
            "Each request only becomes a proposal, at most {count} in any 24 hours. Nothing starts until you accept one.",
            &[("count", count)],
        )
    }

    fn asks_hint(&self) -> String {
        self.text(
            "uia_teams.asks_hint",
            "A permission has no effect while its team is archived or past its deadline, or after one of the two assistants was set up differently.",
        )
        .into()
    }

    /// All permissions of the owner. The host withdraws one only over the
    /// assistant that may ask.
    fn requests(
        &self,
        rows: &[AssistantRequestGrant],
        next: Option<u16>,
        ask_first: bool,
    ) -> Shown {
        let (mut text, mut options) = (Vec::new(), Vec::new());
        if rows.is_empty() {
            text.push(
                self.text(
                    "uia_teams.asks_none",
                    "No permissions yet. You can give one in a team.",
                )
                .into(),
            );
        }
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let mut lines = self.permission(row);
            lines[0].insert_str(0, &format!("{number} · "));
            text.extend(lines);
            if row.revoked {
                continue;
            }
            if row.from != *self.own {
                text.push(self.with(
                    "uia_teams.asks_foreign",
                    "  To withdraw it, first select {member}.",
                    &[("member", row.from.as_str())],
                ));
            } else if self.writable {
                options.push(self.preview(
                    self.with(
                        "uia_teams.asks_withdraw",
                        "Withdraw permission {number}",
                        &[("number", &number)],
                    ),
                    Change::WithdrawRequests {
                        id: row.id.clone(),
                        expected: row.revision.get(),
                    },
                    format!(
                        "{} · {} → {} · {}",
                        row.group,
                        row.from.as_str(),
                        row.to.as_str(),
                        kind(self.language, row.purpose)
                    ),
                ));
            }
        }
        text.push(self.asks_hint());
        if !self.writable {
            text.extend(self.asks_read_only());
        }
        options.extend(self.more(next, |offset| Call::Requests { offset, ask_first }));
        options.push(self.reload());
        (text, options)
    }

    /// Work that assistants propose. The text of each one is foreign, and the
    /// host takes an answer only over the assistant that proposes it.
    fn wishes(&self, rows: &[AssistantWorkWish], next: Option<u16>) -> Shown {
        let mut text = vec![
            self.text(
                "uia_teams.wishes_hint",
                "A proposal starts nothing until you accept it. Its text comes from an assistant and is unverified.",
            )
            .to_owned(),
        ];
        let mut options = Vec::new();
        if rows.is_empty() {
            text.push(self.text("uia_teams.wishes_none", "No proposals.").into());
        }
        for (index, row) in rows.iter().enumerate() {
            let number = (index + 1).to_string();
            text.push(format!(
                "{number} · {} · {} → {} · {} · {}",
                row.group,
                self.assistant(&row.from),
                self.assistant(&row.to),
                kind(self.language, row.purpose),
                wish_state(self.language, row.state)
            ));
            text.push(self.limits(row.max_tokens.get(), row.wall_secs.get().into()));
            text.push(self.with(
                "uia_teams.wish_asked_line",
                "  Proposed at: {time}",
                &[("time", &row.asked_at.to_string())],
            ));
            text.push(self.with(
                "uia_teams.wish_ends_line",
                "  Can be accepted until: {time}",
                &[("time", &row.expires_at.to_string())],
            ));
            text.push(self.with(
                "uia_teams.wish_permission_line",
                "  Permission: {id}",
                &[("id", &row.permission)],
            ));
            if let Some(brief) = &row.brief {
                text.push(self.wish_text(&row.from));
                indented(&mut text, brief);
            }
            if let Some(contribution) = &row.contribution {
                options.push(self.call(
                    self.with(
                        "uia_teams.wish_receipt",
                        "Open the work of proposal {number}",
                        &[("number", &number)],
                    ),
                    Call::Receipt {
                        contribution: contribution.clone(),
                    },
                    None,
                ));
            }
            if row.state != AssistantWishState::Open {
                continue;
            }
            if row.from != *self.own {
                text.push(self.with(
                    "uia_teams.wish_foreign",
                    "  To answer it, first select {member}.",
                    &[("member", row.from.as_str())],
                ));
            } else if self.writable {
                let about = format!(
                    "{} · {} → {} · {}",
                    row.group,
                    row.from.as_str(),
                    row.to.as_str(),
                    kind(self.language, row.purpose)
                );
                let (id, expected) = (row.id.clone(), row.revision.get());
                options.push(self.preview(
                    self.with(
                        "uia_teams.wish_accept",
                        "Accept proposal {number}",
                        &[("number", &number)],
                    ),
                    Change::AcceptWish {
                        id: id.clone(),
                        expected,
                    },
                    about.clone(),
                ));
                options.push(self.preview(
                    self.with(
                        "uia_teams.wish_decline",
                        "Decline proposal {number}",
                        &[("number", &number)],
                    ),
                    Change::DeclineWish { id, expected },
                    about,
                ));
            }
        }
        if !self.writable {
            text.extend(self.asks_read_only());
        }
        options.extend(self.more(next, |offset| Call::Wishes { offset }));
        options.push(self.reload());
        (text, options)
    }

    fn wish_text(&self, from: &AssistantInstanceId) -> String {
        self.with(
            "uia_teams.wish_text",
            "Unverified text of {member}:",
            &[("member", &self.assistant(from))],
        )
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

    fn receipt_of(&self, number: &str, row: &AssistantContribution) -> OptionRow {
        let label = self.with(
            "uia_teams.open_receipt",
            "Open contribution {number}",
            &[("number", number)],
        );
        let contribution = row.id.clone();
        self.call(label, Call::Receipt { contribution }, None)
    }

    /// A compared file has no answer that could differ.
    fn compare(&self, label: String, row: &AssistantContribution) -> Option<OptionRow> {
        (row.kind != Kind::VerifyArtifact).then(|| {
            let contribution = row.id.clone();
            self.call(label, Call::Compare { contribution }, None)
        })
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
            options.push(self.receipt_of(&number, row));
            let label = self.with(
                "uia_teams.compare_row",
                "Compare all answers to the task of contribution {number}",
                &[("number", &number)],
            );
            options.extend(self.compare(label, row));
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
            self.statements(output, &mut text);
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
        options.extend(self.compare(self.compare_label(), row));
        if row.can_cancel {
            let label = self.text("uia_teams.cancel_this", "Cancel this contribution");
            options.push(self.cancel(label.into(), row));
        }
        options.push(self.reload());
        (text, options)
    }

    fn compare_label(&self) -> String {
        self.text("uia_teams.compare", "Compare all answers to this task")
            .into()
    }

    fn statements(&self, output: &AssistantContributionResult, text: &mut Vec<String>) {
        listed(
            text,
            self.text("uia_teams.findings", "Findings"),
            &output.findings,
        );
        listed(
            text,
            self.text("uia_teams.limitations", "Limitations"),
            &output.limitations,
        );
        listed(
            text,
            self.text("uia_teams.questions", "Open questions"),
            &output.open_questions,
        );
    }

    /// Every answer to one task next to each other. Differences stay open, and
    /// no answer is preferred.
    fn comparison(&self, found: &AssistantResultComparison) -> Shown {
        let task = &found.task;
        let mut text = vec![
            format!(
                "{} · {} · {}",
                task.group.as_deref().unwrap_or("—"),
                self.assistant(&task.issuer),
                kind(self.language, task.kind)
            ),
            format!("{}:", field(self.language, Field::Brief)),
        ];
        indented(&mut text, &task.brief);
        text.push(
            self.text(
                "uia_teams.compare_hint",
                "Every answer is a statement of its assistant and unverified. Nothing here decides which one is right.",
            )
            .into(),
        );
        if found.rows.len() == 1 {
            let single = self.text(
                "uia_teams.compare_single",
                "There is no other answer to this task yet.",
            );
            text.push(single.into());
        }
        if found.limited {
            let limited = self.text(
                "uia_teams.compare_limited",
                "There are more answers than one comparison shows.",
            );
            text.push(limited.into());
        }
        let missing = self.text("uia_teams.mark_missing", "without a result");
        for (index, criterion) in task.criteria.iter().enumerate() {
            let mut head = criterion.clone();
            for (marked, key, english) in [
                (
                    found.disagreement(index),
                    "uia_teams.mark_disagreement",
                    "disagreement",
                ),
                (
                    found.unresolved(index),
                    "uia_teams.mark_unresolved",
                    "unresolved",
                ),
            ] {
                if marked {
                    head.push_str(" · ");
                    head.push_str(self.text(key, english));
                }
            }
            text.push(head);
            for row in &found.rows {
                let result = row
                    .outcomes
                    .get(index)
                    .map_or(missing, |found| outcome(self.language, *found));
                text.push(format!(
                    "  {}: {result}",
                    self.assistant(&row.contribution.recipient)
                ));
            }
        }
        let mut options = Vec::new();
        for (index, row) in found.rows.iter().enumerate() {
            let number = (index + 1).to_string();
            let mut lines = self.contribution(&row.contribution);
            lines[0].insert_str(0, &format!("{number} · "));
            text.extend(lines);
            text.push(self.used(row.tokens, row.wall_secs));
            match &row.output {
                Some(output) => self.statements(output, &mut text),
                None if row.omitted => text.push(
                    self.text(
                        "uia_teams.compare_omitted",
                        "This result is too long for the comparison. Open the contribution to read it.",
                    )
                    .into(),
                ),
                None => text.push(format!("  {missing}")),
            }
            options.push(self.receipt_of(&number, &row.contribution));
        }
        self.critiques(found, &mut text, &mut options);
        options.push(self.reload());
        (text, options)
    }

    /// A critique uses an existing grant like every other request. Without one
    /// the owner has to create it on the server.
    fn critiques(
        &self,
        found: &AssistantResultComparison,
        text: &mut Vec<String>,
        options: &mut Vec<OptionRow>,
    ) {
        let before = options.len();
        for row in &found.critiques {
            let shared = found.rows.iter().position(|answer| {
                let result = answer.contribution.result;
                answer.contribution.recipient != row.recipient
                    && row.artifacts.iter().any(|item| Some(item.digest) == result)
            });
            if let Some(shared) = shared
                && requestable(row, self.own, self.writable)
                && let Some(form) = RequestForm::new(row, self.checked)
            {
                let label = self.with(
                    "uia_teams.critique",
                    "Let {member} check the result of contribution {number}",
                    &[
                        ("member", &self.assistant(&row.recipient)),
                        ("number", &(shared + 1).to_string()),
                    ],
                );
                options.push(self.draft(label, Form::Request(form)));
            }
        }
        let results: Vec<_> = found
            .rows
            .iter()
            .filter(|row| row.output.is_some() || row.omitted)
            .collect();
        if options.len() > before || results.is_empty() {
            return;
        }
        text.push(
            self.text(
                "uia_teams.critique_command",
                "No unused grant lets another assistant check one of these results. This command on the server drafts one and grants nothing yet:",
            )
            .into(),
        );
        for row in results {
            text.push(format!(
                "  harw uia team --device {} compare critique --contribution {} --recipient ASSISTANT --max-tokens N --wall-secs N --expires-at TIME --result FILE --grant FILE",
                self.device, row.contribution.id
            ));
        }
    }

    /// One line for each assistant of a task. A part without accepted work is
    /// neither failed nor repeated.
    fn assigned(&self, rows: &[AssistantTaskOutcome], saved: String) -> Vec<String> {
        let mut text = vec![if rows.iter().all(|row| row.contribution.is_some()) {
            saved
        } else {
            self.text(
                "uia_teams.task_partial",
                "The task was not accepted for every assistant. Nothing is repeated by itself.",
            )
            .into()
        }];
        for row in rows {
            match &row.contribution {
                Some(contribution) => text.extend(self.contribution(contribution)),
                None => text.push(self.with(
                    "uia_teams.task_none",
                    "{member}: no accepted work is recorded",
                    &[("member", &self.assistant(&row.recipient))],
                )),
            }
        }
        text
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
            // The host knows whether this result has a task to compare.
            options.push(self.call(
                self.with(
                    "uia_teams.compare_result",
                    "Compare all answers to the task of result {number}",
                    &[("number", &number)],
                ),
                Call::Compare {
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
        let mut rows = self.instructions(&spec.brief, &spec.criteria, &spec.dependencies);
        rows.push(self.limits(spec.max_tokens.get(), spec.wall_secs.get().into()));
        rows.push(self.deadline(spec.deadline));
        rows
    }

    fn instructions(&self, brief: &str, criteria: &[String], works: &[WorkId]) -> Vec<String> {
        let mut rows = vec![format!("{}:", field(self.language, Field::Brief))];
        indented(&mut rows, brief);
        listed(
            &mut rows,
            &format!("{}:", field(self.language, Field::Criteria)),
            criteria,
        );
        let works: Vec<_> = works.iter().map(ToString::to_string).collect();
        listed(
            &mut rows,
            &format!("{}:", field(self.language, Field::Dependencies)),
            &works,
        );
        rows
    }

    fn limits(&self, tokens: u64, seconds: u64) -> String {
        self.with(
            "uia_teams.limits_line",
            "  At most: tokens {tokens}, seconds {seconds}",
            &[
                ("tokens", &tokens.to_string()),
                ("seconds", &seconds.to_string()),
            ],
        )
    }

    fn total(&self, tokens: u64, seconds: u64) -> String {
        self.with(
            "uia_teams.task_total",
            "All together at most: tokens {tokens}, seconds {seconds}",
            &[
                ("tokens", &tokens.to_string()),
                ("seconds", &seconds.to_string()),
            ],
        )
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
            Change::AssignTask {
                request_id,
                group,
                kind: asked,
                recipients,
                task,
            } => {
                let mut rows = vec![
                    self.with(
                        "uia_teams.do_task",
                        "Give one task to {count} assistants in team {id}: {kind}",
                        &[
                            ("count", &recipients.len().to_string()),
                            ("id", group),
                            ("kind", kind(self.language, *asked)),
                        ],
                    ),
                    self.with(
                        "uia_teams.request_id",
                        "  Request {id}",
                        &[("id", request_id)],
                    ),
                ];
                rows.extend(self.instructions(&task.brief, &task.criteria, &task.dependencies));
                let mut total = Some((0_u64, 0_u64));
                for to in recipients {
                    let (tokens, seconds) = (to.max_tokens.get(), u64::from(to.wall_secs.get()));
                    total = total.and_then(|sum| {
                        Some((sum.0.checked_add(tokens)?, sum.1.checked_add(seconds)?))
                    });
                    rows.push(self.assistant(&to.recipient));
                    rows.push(self.with(
                        "uia_teams.request_grant",
                        "  Grant {id}, revision {revision}",
                        &[
                            ("id", &to.grant),
                            ("revision", &to.grant_revision.to_string()),
                        ],
                    ));
                    rows.push(self.limits(tokens, seconds));
                    rows.push(self.deadline(to.deadline));
                }
                rows.extend(total.map(|(tokens, seconds)| self.total(tokens, seconds)));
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
            Change::AllowRequests {
                id,
                group,
                to,
                purpose,
                mode,
                max_requests,
                max_tokens,
                expires_at,
                daily,
                ask_first,
            } => vec![
                self.with(
                    "uia_teams.do_allow_requests",
                    "Allow requests {id} to {member} in team {group}: at most {count}, tokens each {tokens}",
                    &[
                        ("id", id),
                        ("member", &self.assistant(to)),
                        ("group", group),
                        ("count", &max_requests.to_string()),
                        ("tokens", &max_tokens.to_string()),
                    ],
                ),
                self.with(
                    "uia_teams.ask_from",
                    "  Asks by itself: {member}",
                    &[("member", &self.assistant(self.own))],
                ),
                self.ask_purpose(*purpose),
                self.ask_mode(*mode, *ask_first),
                self.ask_end(*expires_at),
                if *ask_first {
                    self.ask_wishes(&max_requests.to_string())
                } else if *daily {
                    self.ask_daily(&max_requests.to_string())
                } else {
                    self.ask_grants()
                },
                if *ask_first {
                    self.text(
                        "uia_teams.ask_shares_first",
                        "Only an accepted proposal goes to the other assistant and its model. The answer enters the conversation of this assistant.",
                    )
                } else if *daily {
                    self.text(
                        "uia_teams.ask_shares_daily",
                        "The other assistant and its model get only the question, unless a grant with content is used. The answer enters the conversation of this assistant.",
                    )
                } else {
                    self.text(
                        "uia_teams.ask_shares",
                        "The other assistant and its model get the question and the content of the grant used. The answer enters the conversation of this assistant.",
                    )
                }
                .into(),
                self.asks_hint(),
            ],
            Change::WithdrawRequests { id, expected } => vec![
                self.with(
                    "uia_teams.do_withdraw_requests",
                    "Withdraw the permission for requests {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                ),
                self.text(
                    "uia_teams.withdraw_hint",
                    "No new request is possible afterwards. Work already accepted under a separate grant goes on.",
                )
                .into(),
                self.text(
                    "uia_teams.withdraw_wishes",
                    "Open proposals under this permission end too.",
                )
                .into(),
            ],
            Change::CreateGrant { grant } => vec![
                self.with(
                    "uia_teams.do_create_grant",
                    "Create a grant for {member} in team {id}: {kind}",
                    &[
                        ("member", &self.assistant(&grant.recipient)),
                        ("id", &grant.group),
                        ("kind", kind(self.language, grant.kind)),
                    ],
                ),
                self.with(
                    "uia_teams.request_id",
                    "  Request {id}",
                    &[("id", &grant.request_id)],
                ),
                self.starts_nothing(),
            ],
            Change::AcceptWish { id, expected } => vec![
                self.with(
                    "uia_teams.do_accept_wish",
                    "Accept proposal {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                ),
                self.text(
                    "uia_teams.accept_hint",
                    "Exactly this work then starts once.",
                )
                .into(),
            ],
            Change::DeclineWish { id, expected } => vec![
                self.with(
                    "uia_teams.do_decline_wish",
                    "Decline proposal {id}, revision {revision}",
                    &[("id", id), ("revision", &revision(expected))],
                ),
                self.text(
                    "uia_teams.decline_hint",
                    "Nothing starts, and the text is removed.",
                )
                .into(),
            ],
        }
    }

    fn starts_nothing(&self) -> String {
        self.text(
            "uia_teams.grant_starts_nothing",
            "A new grant starts nothing. It can be used once.",
        )
        .into()
    }

    /// Everything that a new grant or an accepted proposal allows, as the host
    /// would write it.
    fn grant_summary(
        &self,
        change: &Change,
        preview: &AssistantGrantPreview,
        review_until: Timestamp,
    ) -> Vec<String> {
        let mut rows = self.describe(change);
        rows.push(format!(
            "  {} · {} → {} · {}",
            preview.group,
            self.assistant(&preview.issuer),
            self.assistant(&preview.recipient),
            kind(self.language, preview.kind)
        ));
        rows.push(
            match (
                &preview.project,
                &preview.plan,
                preview.plan_revision,
                &preview.step,
            ) {
                (Some(project), Some(plan), Some(revision), Some(step)) => {
                    self.step(project, plan, revision, step)
                }
                _ => self.stepless(),
            },
        );
        let results: &[String] = if let Change::CreateGrant { grant } = change {
            rows.push(format!("{}:", field(self.language, Field::Brief)));
            &grant.results
        } else {
            rows.push(self.wish_text(&preview.issuer));
            &[]
        };
        indented(&mut rows, &preview.brief);
        rows.push(
            self.text(
                "uia_teams.grant_shares",
                "The recipient can then read all of this:",
            )
            .into(),
        );
        // The first item is the text, and the results follow in their order.
        for (index, item) in preview.shared.iter().enumerate() {
            let digest = item.digest.to_string();
            let bytes = self.number(item.bytes.map(u64::from));
            rows.push(match index.checked_sub(1) {
                None => self.with(
                    "uia_teams.grant_shared_text",
                    "  The text above: {digest}, bytes: {bytes}",
                    &[("digest", &digest), ("bytes", &bytes)],
                ),
                Some(at) => self.with(
                    "uia_teams.grant_shared_result",
                    "  Result of contribution {id}: {digest}, bytes: {bytes}",
                    &[
                        ("id", results.get(at).map_or("—", String::as_str)),
                        ("digest", &digest),
                        ("bytes", &bytes),
                    ],
                ),
            });
        }
        rows.push(self.with(
            "uia_teams.grant_model_line",
            "  It goes to the model of the recipient: provider {provider}, model {model}",
            &[
                ("provider", &preview.recipient_provider),
                ("model", &preview.recipient_model),
            ],
        ));
        rows.push(self.limits(preview.max_tokens.get(), preview.wall_secs.get().into()));
        rows.push(self.ask_end(Some(preview.expires_at)));
        rows.push(self.review_until(review_until));
        rows
    }

    fn review_until(&self, time: Timestamp) -> String {
        self.with(
            "uia_teams.review_until",
            "This review ends at {time}",
            &[("time", &time.to_string())],
        )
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
        let task = matches!(change, Change::AssignTask { .. });
        if task || matches!(change, Change::RequestContribution { .. }) {
            if shared.is_empty() {
                let none = self.text("uia_teams.shares_nothing", "No content is shared.");
                rows.push(none.into());
            } else {
                let heading = if task {
                    self.text(
                        "uia_teams.task_shares",
                        "Every one of these assistants can then read this content:",
                    )
                } else {
                    self.text(
                        "uia_teams.shares",
                        "The recipient can then read this content:",
                    )
                };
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
        rows.push(self.review_until(review_until));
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
            Outcome::TaskAssigned { rows, replay } => self.assigned(rows, saved(replay)),
            Outcome::RequestsSaved { grant, replay } => {
                let mut rows = vec![saved(replay)];
                rows.extend(self.permission(grant));
                rows
            }
            Outcome::GrantCreated { grant, replay } => {
                let mut rows = vec![if *replay {
                    saved(replay)
                } else {
                    self.text("uia_teams.grant_created", "The grant is created.")
                        .into()
                }];
                rows.extend(self.grant(grant));
                rows.push(self.starts_nothing());
                rows
            }
            Outcome::WishDeclined { wish, replay } => vec![if *replay {
                saved(replay)
            } else {
                self.with(
                    "uia_teams.wish_declined",
                    "Proposal {id} is declined. Nothing was started.",
                    &[("id", &wish.id)],
                )
            }],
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
            | Outcome::Comparison { .. }
            | Outcome::Proposals { .. }
            | Outcome::Evidence { .. }
            | Outcome::Requests { .. }
            | Outcome::Wishes { .. }
            | Outcome::Review { .. }
            | Outcome::GrantReview { .. } => return None,
        })
    }

    /// Answers about a new grant and about proposals that need more than a new
    /// read of the teams. None for every other answer.
    fn granted(&self, change: &Change, result: &Outcome) -> Option<Shown> {
        match (change, result) {
            (Change::CreateGrant { grant: asked }, Outcome::GrantCreated { grant, .. }) => {
                let mut options = vec![self.grants_open(&asked.group)];
                // Only a draft. The owner checks and sends it.
                if requestable(grant, self.own, self.writable)
                    && let Some(mut form) = RequestForm::new(grant, self.checked)
                {
                    form.brief.clone_from(&asked.brief);
                    let label = self.text(
                        "uia_teams.grant_request_now",
                        "Request this work with the new grant",
                    );
                    options.insert(0, self.draft(label.into(), Form::Request(form)));
                }
                options.push(self.reload());
                Some((self.answered(result)?, options))
            }
            (Change::CreateGrant { .. } | Change::AcceptWish { .. }, Outcome::Protected {}) => {
                let text = vec![
                    self.text(
                        "uia_teams.grant_protected",
                        "Not changed. The server does not allow this work. Both assistants must be active members of a current team, and the recipient needs its own model. The step, the results, the limits and the end must fit the team.",
                    )
                    .into(),
                    self.text(
                        "uia_teams.grant_reconfirm",
                        "If this device was released before this version, run this on the server again and confirm it:",
                    )
                    .into(),
                    format!("  {}", manage_command(self.device, self.own)),
                ];
                Some((text, vec![self.reload()]))
            }
            (
                Change::CreateGrant { grant },
                Outcome::Conflict {
                    current_revision: Some(_),
                },
            ) => {
                let text = self.text(
                    "uia_teams.grant_exists",
                    "This grant exists already. Nothing changed.",
                );
                let options = vec![self.grants_open(&grant.group), self.reload()];
                Some((vec![text.into()], options))
            }
            (
                Change::CreateGrant { grant },
                Outcome::Conflict {
                    current_revision: None,
                },
            ) => {
                let text = self.text(
                    "uia_teams.grant_moved",
                    "The state has changed. No grant was created.",
                );
                let options = vec![
                    self.grant_retry(change),
                    self.grants_open(&grant.group),
                    self.reload(),
                ];
                Some((vec![text.into()], options))
            }
            (Change::AcceptWish { .. } | Change::DeclineWish { .. }, Outcome::Conflict { .. })
            | (Change::DeclineWish { .. }, Outcome::WishDeclined { .. }) => Some((
                self.answered(result)?,
                vec![self.wishes_open(), self.reload()],
            )),
            _ => None,
        }
    }

    /// A new preview of exactly the same grant. The owner confirms it again.
    fn grant_retry(&self, change: &Change) -> OptionRow {
        let label = self.text("uia_teams.grant_retry", "Check the same grant again");
        let action = Call::Preview {
            change: change.clone(),
        };
        self.call(label.into(), action, None)
    }

    /// The answer to a new grant is lost. The grants of the team or a new
    /// preview show whether it exists. Nothing is sent again by itself.
    fn unconfirmed(&self, change: &Change) -> Shown {
        let lost = self.text(
            "personal.review_lost",
            "Change unconfirmed. Reopen the current status before any retry.",
        );
        let mut options = Vec::new();
        if let Change::CreateGrant { grant } = change {
            options.push(self.grants_open(&grant.group));
            options.push(self.grant_retry(change));
        }
        options.push(self.reload());
        (vec![lost.into()], options)
    }

    fn input(&self, form: &Form, entry: Field) -> OptionRow {
        let input = Input::new(form.clone(), entry, self.review.to_owned());
        OptionRow {
            label: self.with(
                "uia_teams.enter",
                "Enter: {field}",
                &[("field", &self.entry(form, entry))],
            ),
            command: Command::EditNote(NoteEditor::Owner(OwnerEditor::Teams(input))),
            confirmation: None,
        }
    }

    /// Name of an entry, with its assistant if it is not for all.
    fn entry(&self, form: &Form, entry: Field) -> String {
        let name = field(self.language, entry);
        match form.recipient(entry) {
            Some(recipient) => format!("{name} · {}", self.assistant(recipient)),
            None => name.to_owned(),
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
            let name = self.entry(form, *entry);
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
        text.push(if form.listed {
            self.listed_hint()
        } else {
            self.text(
                "uia_teams.artifacts_hint",
                "List exactly the content that the grant approves. The server refuses any other list.",
            )
            .into()
        });
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        let open = FIELDS
            .into_iter()
            .filter(|entry| !(form.listed && *entry == Field::Artifacts));
        options.extend(open.map(|entry| self.input(&whole, entry)));
        options.push(self.draft(
            self.lifetime(form.deadline()),
            Form::Request(form.clone().turn_deadline()),
        ));
        options.push(self.discard());
        (text, options)
    }

    fn ask_form(&self, form: &AskForm, ready: bool) -> Shown {
        let whole = Form::Ask(form.clone());
        let member = form.recipient().map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |to| self.assistant(to),
        );
        let mut fields = vec![Field::TokensEach];
        if form.mode == AssistantRequestMode::Standing {
            fields.insert(0, Field::Requests);
        }
        let mut text = vec![
            self.with(
                "uia_teams.form_ask",
                "Draft: {from} may ask {member} in team {id} by itself. Nothing is allowed yet.",
                &[
                    ("from", &self.assistant(self.own)),
                    ("member", &member),
                    ("id", &form.group),
                ],
            ),
            self.ask_purpose(form.purpose),
            self.ask_mode(form.mode, form.ask_first),
        ];
        self.values(&whole, &fields, &mut text);
        let open = self.text(
            "uia_teams.ask_end_open",
            "Change the end: stands until you withdraw it",
        );
        let turn_end = match form.end() {
            Some(AskEnd::Withdrawn) => {
                text.push(self.ask_end(None));
                open.to_owned()
            }
            Some(AskEnd::At(time)) => {
                text.push(self.ask_end(Some(time)));
                self.ask_end_at(&time.to_string())
            }
            // The draft stays incomplete until another end is chosen.
            None => self.ask_end_at(self.text("uia_teams.unknown", "unknown")),
        };
        match (form.mode, form.requests()) {
            (AssistantRequestMode::OneTask, _) => text.push(self.ask_grants()),
            (AssistantRequestMode::Standing, Some(count)) => text.push(if form.ask_first {
                self.ask_wishes(&count.to_string())
            } else {
                self.ask_daily(&count.to_string())
            }),
            // Without a number there is nothing true to say yet.
            (AssistantRequestMode::Standing, None) => {}
        }
        text.push(self.asks_hint());
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        options.extend(fields.iter().map(|entry| self.input(&whole, *entry)));
        if form.others.len() > 1 {
            options.push(self.draft(
                self.with(
                    "uia_teams.ask_turn_member",
                    "Choose the next assistant. Now: {member}",
                    &[("member", &member)],
                ),
                Form::Ask(form.clone().turn_recipient()),
            ));
        }
        options.push(self.draft(
            self.with(
                "uia_teams.ask_turn_purpose",
                "Change the purpose: {kind}",
                &[("kind", kind(self.language, form.purpose))],
            ),
            Form::Ask(form.clone().turn_purpose()),
        ));
        options.push(self.draft(
            self.with(
                "uia_teams.ask_turn_mode",
                "Change the scope: {mode}",
                &[("mode", scope(self.language, form.mode, form.ask_first))],
            ),
            Form::Ask(form.clone().turn_mode()),
        ));
        options.push(self.draft(turn_end, Form::Ask(form.clone().turn_end())));
        options.push(self.discard());
        (text, options)
    }

    fn ask_end_at(&self, time: &str) -> String {
        self.with(
            "uia_teams.ask_end_at",
            "Change the end: {time}",
            &[("time", time)],
        )
    }

    /// A new grant for one piece of work of another assistant.
    fn grant_form(&self, form: &GrantForm, ready: bool) -> Shown {
        let whole = Form::Grant(form.clone());
        let member = form.recipient().map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |to| self.assistant(to),
        );
        let mut fields = vec![Field::WorkText, Field::WorkTokens, Field::WorkTime];
        if form.planned {
            fields.insert(1, Field::Step);
        }
        let mut text = vec![
            self.with(
                "uia_teams.form_grant",
                "Draft for a grant for one piece of work of {member} in team {id}. Nothing is created yet.",
                &[("member", &member), ("id", form.group())],
            ),
            self.starts_nothing(),
            self.ask_purpose(form.kind),
        ];
        self.values(&whole, &fields, &mut text);
        // Without an end the draft stays incomplete until another one is chosen.
        let turn_end = match form.end() {
            Some(time) => {
                text.push(self.ask_end(Some(time)));
                if form.lifetime.is_none() {
                    self.text(
                        "uia_teams.grant_until_team",
                        "Change the end: at the deadline of the team",
                    )
                    .to_owned()
                } else {
                    self.ask_end_at(&time.to_string())
                }
            }
            None => self.ask_end_at(self.text("uia_teams.unknown", "unknown")),
        };
        let mut picks = Vec::new();
        for (at, result) in form.results.iter().enumerate() {
            let number = (at + 1).to_string();
            text.push(self.result_line(&number, &result.author, result.kind, result.updated_at));
            picks.push(self.draft(
                self.with(
                    "uia_teams.grant_leave_out",
                    "Leave out result {number}",
                    &[("number", &number)],
                ),
                Form::Grant(form.clone().leave_out(at)),
            ));
        }
        if form.results.len() < GRANT_RESULTS {
            let mut picking = form.clone();
            picking.picking = Some(0);
            picks.push(self.draft(self.grant_pick(), Form::Grant(picking)));
        }
        if form.own_result() {
            text.push(
                self.text(
                    "uia_teams.grant_own_result",
                    "The recipient cannot check its own result. Leave that result out or choose another assistant or purpose.",
                )
                .into(),
            );
        }
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        options.extend(fields.iter().map(|entry| self.input(&whole, *entry)));
        if form.may_turn() {
            options.push(self.draft(
                self.with(
                    "uia_teams.ask_turn_member",
                    "Choose the next assistant. Now: {member}",
                    &[("member", &member)],
                ),
                Form::Grant(form.clone().turn_recipient()),
            ));
        }
        options.push(self.draft(
            self.with(
                "uia_teams.ask_turn_purpose",
                "Change the purpose: {kind}",
                &[("kind", kind(self.language, form.kind))],
            ),
            Form::Grant(form.clone().turn_kind()),
        ));
        options.push(self.draft(turn_end, Form::Grant(form.clone().turn_end())));
        options.extend(picks);
        options.push(self.discard());
        (text, options)
    }

    fn grant_pick(&self) -> String {
        self.text(
            "uia_teams.grant_pick",
            "Also share a finished result of this team",
        )
        .into()
    }

    fn result_line(
        &self,
        number: &str,
        author: &AssistantInstanceId,
        done: Kind,
        updated_at: Option<Timestamp>,
    ) -> String {
        let time = updated_at.map_or_else(
            || self.text("uia_teams.unknown", "unknown").to_owned(),
            |time| time.to_string(),
        );
        self.with(
            "uia_teams.grant_result_line",
            "Result {number}: {kind} by {member}, last change {time}",
            &[
                ("number", number),
                ("kind", kind(self.language, done)),
                ("member", &self.assistant(author)),
                ("time", &time),
            ],
        )
    }

    /// Only the results of one page that this draft could share.
    fn results(
        &self,
        form: &GrantForm,
        rows: &[AssistantContribution],
        next: Option<u16>,
    ) -> Shown {
        let fitting = rows.iter().filter(|row| form.accepts(row));
        let mut options: Vec<_> = fitting
            .enumerate()
            .map(|(at, row)| {
                let number = (at + 1).to_string();
                self.draft(
                    self.result_line(&number, &row.recipient, row.kind, row.updated_at),
                    Form::Grant(form.clone().share(row)),
                )
            })
            .collect();
        let text = if options.is_empty() {
            self.text(
                "uia_teams.grant_pick_none",
                "No finished result on this page can be shared with this grant.",
            )
            .into()
        } else {
            self.grant_pick()
        };
        if next.is_some() {
            let mut later = form.clone();
            later.picking = next;
            let label = self.text("uia_teams.next_page", "Next page");
            options.push(self.draft(label.into(), Form::Grant(later)));
        }
        let mut back = form.clone();
        back.picking = None;
        options.push(self.draft(
            self.text("uia_teams.back_form", "Back to the draft").into(),
            Form::Grant(back),
        ));
        (vec![text], options)
    }

    fn listed_hint(&self) -> String {
        self.text(
            "uia_teams.artifacts_listed",
            "The grant approves exactly this shared content. It is sent like this and cannot be changed.",
        )
        .into()
    }

    /// One task with its own limits for every chosen assistant.
    fn task_form(&self, form: &TaskForm, ready: bool) -> Shown {
        const SHARED: [Field; 3] = [Field::Brief, Field::Criteria, Field::Dependencies];
        let whole = Form::Task(form.clone());
        let mut text = vec![self.with(
            "uia_teams.form_task",
            "Draft for one task for several assistants in team {id}: {kind}. Nothing is sent yet.",
            &[
                ("id", &form.group),
                ("kind", kind(self.language, form.kind)),
            ],
        )];
        self.values(&whole, &SHARED, &mut text);
        self.values(&whole, &[Field::Artifacts], &mut text);
        text.push(self.listed_hint());
        text.push(
            self.text(
                "uia_teams.task_pick",
                "Choose at least two assistants. Each one gets the same task with its own limits.",
            )
            .into(),
        );
        let mut picks = Vec::new();
        for (at, part) in form.parts.iter().enumerate() {
            let number = (at + 1).to_string();
            let member = self.assistant(&part.recipient);
            let choice = if part.chosen {
                self.text("uia_teams.task_chosen", "chosen")
            } else {
                self.text("uia_teams.task_not_chosen", "not chosen")
            };
            text.push(format!("{number} · {member} · {choice}"));
            text.push(format!(
                "  {}",
                self.with(
                    "uia_teams.grant_maximum",
                    "The grant allows at most: tokens {tokens}, seconds {seconds}",
                    &[
                        ("tokens", &self.number(part.token_limit)),
                        ("seconds", &self.number(part.wall_limit)),
                    ],
                )
            ));
            let args = [("number", number.as_str()), ("member", member.as_str())];
            let label = if part.chosen {
                self.with("uia_teams.task_out", "Leave out {number}: {member}", &args)
            } else {
                self.with("uia_teams.task_in", "Choose {number}: {member}", &args)
            };
            picks.push(self.draft(label, Form::Task(form.clone().turn(at))));
            if part.chosen
                && let Ok(at) = u8::try_from(at)
            {
                let limits = [Field::TokensOf(at), Field::TimeOf(at)];
                self.values(&whole, &limits, &mut text);
                text.extend(form.deadline(part).map(|deadline| self.deadline(deadline)));
                picks.extend(limits.map(|entry| self.input(&whole, entry)));
            }
        }
        text.extend(
            form.total()
                .map(|(tokens, seconds)| self.total(tokens, seconds)),
        );
        let mut options = Vec::new();
        options.extend(self.check(&whole, ready, &mut text));
        options.extend(SHARED.map(|entry| self.input(&whole, entry)));
        options.extend(picks);
        // A grant that ends earlier keeps its own, earlier deadline.
        let latest = form
            .parts
            .iter()
            .filter_map(|part| form.deadline(part))
            .max();
        options.push(self.draft(
            self.lifetime(latest),
            Form::Task(form.clone().turn_deadline()),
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
        &'a self,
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
            device: self.source.enrollment.local.node_id().as_str(),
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

    /// A draft changes nothing. It keeps the permission time, unless it lists
    /// members or results to choose from.
    async fn teams_form(
        &mut self,
        form: &Form,
        review: &str,
        ready: bool,
    ) -> Result<Report, String> {
        if let Form::Grant(form) = form
            && let Some(offset) = form.picking
        {
            return self.teams_results(form, offset, review).await;
        }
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
            Form::Task(form) => context.task_form(form, ready),
            Form::Ask(form) => context.ask_form(form, ready),
            Form::Grant(form) => context.grant_form(form, ready),
            Form::Coordinator(form) => context.coordinators(form),
        };
        self.teams_page(json!({ "status": "draft" }), shown)
    }

    /// One page of finished results for a draft. This is a plain read.
    async fn teams_results(
        &mut self,
        form: &GrantForm,
        offset: u16,
        review: &str,
    ) -> Result<Report, String> {
        let action = Call::Contributions {
            group: Some(form.group().to_owned()),
            offset,
        };
        let answer = self.teams_send(action.clone(), Some(review), None).await?;
        let (reply, start, review) = match answer {
            Answer::Reply(reply, start, review) => (*reply, start, review),
            Answer::Refused(refusal) => return self.teams_refused(&refusal),
            Answer::Unconfirmed => return Err(CHANGED.into()),
        };
        self.teams_lease(start, &reply, reply.expires_at)?;
        let Outcome::Contributions { rows, next_offset } = &reply.result else {
            return Err(UNAVAILABLE.into());
        };
        let own = self.teams_own()?;
        let context = self.teams_context(&own, &review, true, Timestamp::UNIX_EPOCH);
        let mut shown = context.results(form, rows, *next_offset);
        if at_limit(&action, &reply.result) {
            shown.0.push(context.limited());
        }
        self.teams_page(json!({ "status": "draft" }), shown)
    }

    /// Only pages with host data shorten the view.
    fn teams_lease(
        &mut self,
        start: Instant,
        reply: &Reply,
        end: Timestamp,
    ) -> Result<Instant, String> {
        let until = projection_deadline(start, reply.checked_at, end)?;
        let until = self.valid_until.map_or(until, |lease| lease.min(until));
        self.valid_until = Some(until);
        Ok(until)
    }

    /// A change without a readable answer stays unconfirmed. Only a new grant
    /// has a page of its own, because the host knows its request again.
    async fn teams_lost(&self, action: &Call, failure: &'static str) -> Result<Answer, String> {
        let created = matches!(
            action,
            Call::Apply {
                change: Change::CreateGrant { .. },
                ..
            }
        );
        if created && self.verify().await.is_ok() && self.selected().is_ok() {
            return Ok(Answer::Unconfirmed);
        }
        Err(failure.into())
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
                let refused = refusal(&error, sharing_revision.is_some())
                    .or_else(|| incomparable(&request.action, &error))
                    .or_else(|| unsupported(&error, &request.action))
                    .ok_or(failure)?;
                self.verify().await?;
                return Ok(Answer::Refused(refused));
            }
            _ => return self.teams_lost(&request.action, failure).await,
        };
        let checked = async {
            self.verify().await?;
            self.require_grant(reply.grant_revision)?;
            reply.validate_for(&request).map_err(|_| failure)?;
            projection_deadline(start, reply.checked_at, reply.expires_at)?;
            token(
                self.store.binding(),
                &selection,
                grant,
                reply.sharing_revision,
            )
        };
        let checked = checked.await;
        match checked {
            Ok(review) => Ok(Answer::Reply(Box::new(reply), start, review)),
            Err(_) => self.teams_lost(&request.action, failure).await,
        }
    }

    async fn teams_call(
        &mut self,
        mut action: Call,
        review: Option<String>,
        about: Option<String>,
        until: Option<Instant>,
    ) -> Result<Report, String> {
        let mut answer = self
            .teams_send(action.clone(), review.as_deref(), until)
            .await?;
        // An older host still lists its own kinds of permissions.
        let older = matches!(
            (&answer, &action),
            (
                Answer::Refused(Refusal::Unsupported),
                Call::Requests {
                    offset: 0,
                    ask_first: true
                }
            )
        );
        if older {
            action = Call::Requests {
                offset: 0,
                ask_first: false,
            };
            answer = self
                .teams_send(action.clone(), review.as_deref(), until)
                .await?;
        }
        let (reply, start, review) = match answer {
            Answer::Reply(reply, start, review) => (*reply, start, review),
            Answer::Refused(refusal) => return self.teams_refused(&refusal),
            Answer::Unconfirmed => {
                let (Call::Apply { change, .. }, Some(review)) = (&action, &review) else {
                    return Err(UNAVAILABLE.into());
                };
                let own = self.teams_own()?;
                let shown = self
                    .teams_context(&own, review, true, Timestamp::UNIX_EPOCH)
                    .unconfirmed(change);
                return self.teams_page(json!({ "status": "unconfirmed" }), shown);
            }
        };
        let end = match &reply.result {
            Outcome::Review { review_until, .. } | Outcome::GrantReview { review_until, .. } => {
                reply.expires_at.min(*review_until)
            }
            _ => reply.expires_at,
        };
        let until = self.teams_lease(start, &reply, end)?;
        let own = self.teams_own()?;
        let context = self.teams_context(&own, &review, reply.writable, reply.checked_at);
        let mut shown =
            teams_shown(&context, &action, &reply.result, about, until).ok_or(UNAVAILABLE)?;
        if at_limit(&action, &reply.result) {
            shown.0.push(context.limited());
        }
        if older {
            let note = context.text(
                "uia_teams.first_unsupported",
                "This server does not know permissions with “Ask me each time” yet.",
            );
            shown.0.push(note.into());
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
            Refusal::NoComparison => (
                "no_comparison",
                vec![
                    self.label(
                        "uia_teams.no_comparison",
                        "This contribution has no task whose answers could be compared, or it no longer exists.",
                    )
                    .into(),
                ],
            ),
            Refusal::Unsupported => (
                "unsupported",
                vec![
                    self.label(
                        "uia_teams.unsupported",
                        "This is not available on this server.",
                    )
                    .into(),
                ],
            ),
            Refusal::NotShared => {
                let command = manage_command(
                    self.source.enrollment.local.node_id().as_str(),
                    &self.selected()?.instance.key.instance_id,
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

/// Whether the host has to preview the whole work instead of the change alone.
fn grants_work(change: &Change) -> bool {
    matches!(
        change,
        Change::CreateGrant { .. } | Change::AcceptWish { .. }
    )
}

/// The whole summary, and one row that applies exactly this reviewed change.
fn confirmable(
    context: &Context<'_>,
    change: &Change,
    (review, review_until): (&str, Timestamp),
    about: Option<String>,
    until: Instant,
    summary: Vec<String>,
) -> Shown {
    let apply = OptionRow {
        label: context
            .text("uia_teams.apply", "Carry out this change")
            .into(),
        confirmation: Some(summary.join("\n")),
        command: Command::Domain(Domain::Teams(Action::Call {
            action: Box::new(Call::Apply {
                change: change.clone(),
                review: review.to_owned(),
                review_until,
            }),
            review: Some(context.review.to_owned()),
            about,
            until: Some(until),
        })),
    };
    (summary, vec![apply, context.discard()])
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
        (Call::Requests { ask_first, .. }, Outcome::Requests { rows, next_offset }) => {
            context.requests(rows, *next_offset, *ask_first)
        }
        (Call::Wishes { .. }, Outcome::Wishes { rows, next_offset }) => {
            context.wishes(rows, *next_offset)
        }
        (Call::Receipt { .. }, Outcome::Receipt { receipt }) => context.receipt(receipt),
        (Call::Compare { .. }, Outcome::Comparison { comparison }) => {
            context.comparison(comparison)
        }
        (
            Call::Preview { change },
            Outcome::Review {
                review,
                review_until,
                shared,
                invalidated,
            },
        ) if !grants_work(change) => {
            let summary = context.summary(
                change,
                about.as_deref(),
                shared,
                *invalidated,
                *review_until,
            );
            let reviewed = (review.as_str(), *review_until);
            confirmable(context, change, reviewed, about, until, summary)
        }
        (
            Call::Preview { change },
            Outcome::GrantReview {
                review,
                review_until,
                preview,
            },
        ) if grants_work(change) => {
            let summary = context.grant_summary(change, preview, *review_until);
            let reviewed = (review.as_str(), *review_until);
            confirmable(context, change, reviewed, about, until, summary)
        }
        (
            Call::Preview {
                change: Change::AllowRequests { .. },
            }
            | Call::Apply {
                change: Change::AllowRequests { .. },
                ..
            },
            Outcome::Protected {},
        ) => {
            let text = context.text(
                "uia_teams.asks_protected",
                "Not allowed. Both assistants must be active members of a current team, and the asked one needs its own model. Only one permission for the same assistants and purpose can be open.",
            );
            (vec![text.into()], vec![context.reload()])
        }
        (Call::Preview { change } | Call::Apply { change, .. }, result) => {
            if let Some(shown) = context.granted(change, result) {
                return Some(shown);
            }
            let text = context.answered(result)?;
            let mut options = Vec::new();
            if let Outcome::TaskAssigned { rows, .. } = result {
                let first = rows.iter().find_map(|row| row.contribution.as_ref());
                options.extend(first.and_then(|row| context.compare(context.compare_label(), row)));
            }
            options.push(context.reload());
            (text, options)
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
        (Call::Requests { offset, .. }, Outcome::Requests { rows, next_offset }) => {
            (offset, rows.len(), next_offset)
        }
        (Call::Wishes { offset }, Outcome::Wishes { rows, next_offset }) => {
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
            device: "phone",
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
        // Editing, another coordinator, a permission to ask and a grant.
        assert_eq!(drafts(&options), 4);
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
        for (context, team, reason) in [
            (context(&one, false), &team, "can only view"),
            (context(&one, true), &archived, "is archived"),
        ] {
            let (text, options) = context.team(team);
            assert!(text.iter().any(|row| row.contains(reason)), "{reason}");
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

    fn permission(
        from: &str,
        revoked: bool,
        used: Option<u32>,
    ) -> TestResult<AssistantRequestGrant> {
        Ok(serde_json::from_value(json!({
            "id": "reviews", "revision": 3, "group": "travel", "from": from, "to": "two",
            "purpose": "review", "mode": "standing", "max_requests": 5, "max_tokens": 400,
            "revoked": revoked, "used": used
        }))?)
    }

    #[test]
    fn a_listed_permission_is_withdrawn_only_over_its_own_assistant() -> TestResult {
        let one = id("one")?;
        let mut ended = permission("one", false, Some(0))?;
        ended.expires_at = Some(Timestamp::UNIX_EPOCH);
        let action = Call::Requests {
            offset: 0,
            ask_first: true,
        };
        for (row, writable, offered, reason) in [
            (permission("one", false, None)?, true, true, "given"),
            // An ended one can still be withdrawn.
            (ended, true, true, "ended"),
            (permission("one", true, None)?, true, false, "withdrawn"),
            (
                permission("three", false, None)?,
                true,
                false,
                "first select three",
            ),
            (
                permission("one", false, None)?,
                false,
                false,
                "can only view",
            ),
        ] {
            let used = row.used;
            let result = Outcome::Requests {
                rows: vec![row],
                next_offset: None,
            };
            let context = context(&one, writable);
            let (text, options) =
                teams_shown(&context, &action, &result, None, Instant::now()).ok_or("page")?;
            let text = text.join("\n");
            assert!(text.contains(reason), "{reason}");
            let expected = match used {
                None => "Requests: unknown of at most 5",
                Some(_) => "Requests: 0 of at most 5",
            };
            assert!(text.contains(expected), "{expected}");
            let changes = previews(options);
            assert_eq!(changes.len(), usize::from(offered), "{reason}");
            assert!(changes.iter().all(|change| {
                matches!(change, Change::WithdrawRequests { id, expected: 3 } if id == "reviews")
            }));
        }
        Ok(())
    }

    #[test]
    fn only_a_daily_permission_says_that_its_number_counts_per_day() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        for daily in [false, true] {
            let mut row = permission("one", false, Some(0))?;
            row.daily = daily;
            let text = context.permission(&row).join("\n");
            assert_eq!(text.contains("The number counts for any 24 hours"), daily);
        }
        Ok(())
    }

    fn ask(checked: Timestamp) -> TestResult<AskForm> {
        let form = AskForm::new(&group("one")?, &id("one")?, checked);
        Ok(form.map_err(|_| "a permission is possible")?)
    }

    fn filled(form: AskForm) -> TestResult<Form> {
        Ok(Form::Ask(form)
            .with(Field::Requests, "5")
            .and_then(|form| form.with(Field::TokensEach, "400"))
            .ok_or("entries")?)
    }

    #[test]
    fn the_same_permission_keeps_its_name_until_a_later_page() -> TestResult {
        let first = ask(Timestamp::UNIX_EPOCH)?;
        assert!(change(&Form::Ask(first.clone()))?.is_none());
        let name = |form: AskForm| -> TestResult<String> {
            match change(&filled(form)?)?.ok_or("complete")? {
                Change::AllowRequests {
                    id,
                    to,
                    expires_at: None,
                    daily: true,
                    ..
                } if to.as_str() == "two" => Ok(id),
                _ => Err("permission".into()),
            }
        };
        let known = name(first.clone())?;
        assert_eq!(known.len(), 36);
        assert_eq!(known, name(first.clone())?);
        assert_ne!(known, name(ask(Timestamp::from_second(1)?)?)?);
        // A single request needs no number.
        let once = Form::Ask(first.turn_mode())
            .with(Field::TokensEach, "400")
            .ok_or("tokens")?;
        assert!(matches!(
            change(&once)?,
            Some(Change::AllowRequests {
                max_requests,
                daily: false,
                ..
            }) if max_requests.get() == 1
        ));
        Ok(())
    }

    #[test]
    fn a_permission_is_confirmed_with_everything_it_allows() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let form = filled(ask(Timestamp::UNIX_EPOCH)?.turn_purpose())?;
        let action = Call::Preview {
            change: change(&form)?.ok_or("change")?,
        };
        let result = Outcome::Review {
            review: "ef".repeat(32),
            review_until: Timestamp::from_second(60)?,
            shared: Vec::new(),
            invalidated: 0,
        };
        let shown = |result: &Outcome| teams_shown(&context, &action, result, None, Instant::now());
        let (_, options) = shown(&result).ok_or("review")?;
        let summary = options
            .iter()
            .find_map(|row| row.confirmation.as_deref())
            .ok_or("summary")?;
        for expected in [
            "to two in team travel",
            "at most 5, tokens each 400",
            "Asks by itself: one (this assistant)",
            "Purpose: Check a result",
            "Scope: Several requests",
            "until you withdraw it",
            "in any 24 hours",
            "No further grant is needed",
            "get only the question",
        ] {
            assert!(summary.contains(expected), "{expected}");
        }
        // A permission for one task still needs its grant.
        let once = Form::Ask(ask(Timestamp::UNIX_EPOCH)?.turn_mode())
            .with(Field::TokensEach, "400")
            .ok_or("tokens")?;
        let action_once = Call::Preview {
            change: change(&once)?.ok_or("change")?,
        };
        let (_, options) =
            teams_shown(&context, &action_once, &result, None, Instant::now()).ok_or("review")?;
        let summary = options
            .iter()
            .find_map(|row| row.confirmation.as_deref())
            .ok_or("summary")?;
        assert!(summary.contains("uses up one unused grant"));
        assert!(!summary.contains("in any 24 hours"));
        let (text, _) = shown(&Outcome::Protected {}).ok_or("refusal")?;
        assert!(text[0].contains("needs its own model"));
        Ok(())
    }

    /// Unused grants for both assistants with the same content.
    fn task_grants() -> TestResult<Vec<Grant>> {
        let mut rows = vec![grant(true)?, grant(true)?];
        rows[1].id = "ac".repeat(32);
        rows[1].recipient = id("three")?;
        for row in &mut rows {
            row.artifacts = vec![serde_json::from_value(
                json!({ "digest": "12".repeat(32) }),
            )?];
        }
        Ok(rows)
    }

    #[test]
    fn a_task_is_previewed_with_every_assistant_and_the_sum() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let rows = task_grants()?;
        let (_, options) = context.grants(&rows, None, None);
        // One draft for each grant and one for both together.
        assert_eq!(drafts(&options), 3);
        let open: Vec<_> = rows.iter().collect();
        let forms = TaskForm::offers(&open, Timestamp::UNIX_EPOCH);
        let form = forms.into_iter().next().ok_or("task")?;
        assert!(change(&Form::Task(form.clone().turn(0)))?.is_none());
        let form = Form::Task(form.turn(0).turn(1))
            .with(Field::Brief, "Compare both routes")
            .ok_or("brief")?;
        let asked = change(&form)?.ok_or("complete")?;
        assert!(change(&form)?.is_some_and(|again| again == asked));
        let Form::Task(draft) = &form else {
            return Err("task".into());
        };
        let (text, _) = context.task_form(draft, true);
        assert!(text.iter().any(|row| row.contains(&"12".repeat(32))));

        let text = context
            .summary(&asked, None, &rows[0].artifacts, 0, Timestamp::UNIX_EPOCH)
            .join("\n");
        for expected in [
            "two",
            "three",
            "Compare both routes",
            "All together at most: tokens 1000, seconds 120",
            "Every one of these",
            "size unknown",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        let answer = Outcome::TaskAssigned {
            rows: serde_json::from_value(json!([
                {"recipient": "two", "contribution": contribution(false)?},
                {"recipient": "three"}
            ]))?,
            replay: false,
        };
        let text = context.answered(&answer).ok_or("answer")?.join("\n");
        assert!(text.contains("three: no accepted work is recorded"));
        assert!(!text.contains("Saved") && !text.contains("Failed"));
        Ok(())
    }

    #[test]
    fn a_comparison_marks_differences_and_offers_only_existing_grants() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let row = |recipient: &str, outcomes: serde_json::Value| {
            json!({
                "contribution": {
                    "id": "cd".repeat(32), "revision": 4, "issuer": "one",
                    "recipient": recipient, "kind": "analysis", "state": "completed",
                    "result": "12".repeat(32), "can_cancel": false
                },
                "outcomes": outcomes, "omitted": true, "tokens": 0
            })
        };
        let mut found: AssistantResultComparison = serde_json::from_value(json!({
            "task": {
                "issuer": "one", "kind": "analysis", "brief": "Compare both routes",
                "criteria": ["Times fit", "Costs fit"]
            },
            "rows": [
                row("two", json!(["met", "met"])),
                row("three", json!(["not_met", "unresolved"])),
                {
                    "contribution": contribution(false)?,
                    "omitted": false
                }
            ],
            "limited": false
        }))?;
        let (text, options) = context.comparison(&found);
        assert!(text.contains(&"Times fit · disagreement".to_owned()));
        assert!(text.contains(&"Costs fit · unresolved".to_owned()));
        assert!(text.iter().any(|row| row == "  two: without a result"));
        assert!(
            text.iter()
                .any(|row| row.contains("tokens 0, seconds unknown"))
        );
        assert!(text.iter().any(|row| row.contains("compare critique")));
        assert_eq!(drafts(&options), 0);

        let mut critique = task_grants()?.remove(1);
        critique.recipient = id("four")?;
        critique.kind = Kind::Review;
        found.critiques.push(critique);
        found.rows.truncate(1);
        let (text, options) = context.comparison(&found);
        assert_eq!(drafts(&options), 1);
        assert!(!text.iter().any(|row| row.contains("compare critique")));
        assert!(text.iter().any(|row| row.contains("no other answer")));
        Ok(())
    }

    #[test]
    fn only_a_missing_comparison_is_an_expected_answer() {
        let contribution = || "cd".repeat(32);
        let missing = SdkError::RemoteCall(RemoteCallErrorKind::NotFound);
        let compare = Call::Compare {
            contribution: contribution(),
        };
        let receipt = Call::Receipt {
            contribution: contribution(),
        };
        assert!(incomparable(&compare, &missing).is_some());
        assert!(incomparable(&receipt, &missing).is_none());
        let lost = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert!(incomparable(&compare, &lost).is_none());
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

    /// The reads that these rows would send.
    fn calls(options: &[OptionRow]) -> Vec<Call> {
        options
            .iter()
            .filter_map(|row| match &row.command {
                Command::Domain(Domain::Teams(Action::Call { action, .. })) => {
                    Some((**action).clone())
                }
                _ => None,
            })
            .collect()
    }

    fn work(checked: Timestamp) -> TestResult<GrantForm> {
        let form = GrantForm::new(&group("one")?, &id("one")?, checked);
        Ok(form.map_err(|_| "a grant is possible")?)
    }

    fn written(form: GrantForm) -> TestResult<Form> {
        Ok(Form::Grant(form)
            .with(Field::WorkText, "Compare both routes")
            .and_then(|form| form.with(Field::WorkTokens, "400"))
            .and_then(|form| form.with(Field::WorkTime, "60"))
            .ok_or("entries")?)
    }

    fn created(form: &Form) -> TestResult<Change> {
        Ok(change(form)?.ok_or("complete")?)
    }

    fn free_grant() -> TestResult<Grant> {
        let mut free = grant(true)?;
        free.project = format!("uia-work-{}", "1".repeat(8));
        free.plan = "uia-work".into();
        free.step = "technical-name".into();
        Ok(free)
    }

    #[test]
    fn the_same_grant_keeps_its_request_until_a_later_page() -> TestResult {
        let first = work(Timestamp::UNIX_EPOCH)?;
        assert!(change(&Form::Grant(first.clone()))?.is_none());
        let name = |form: GrantForm| -> TestResult<String> {
            let asked = created(&written(form)?)?;
            asked.validate()?;
            match asked {
                Change::CreateGrant { grant } if grant.recipient.as_str() == "two" => {
                    Ok(grant.request_id)
                }
                _ => Err("grant".into()),
            }
        };
        let known = name(first.clone())?;
        assert_eq!(known, name(first.clone())?);
        assert_ne!(known, name(first.clone().turn_kind())?);
        assert_ne!(known, name(work(Timestamp::from_second(1)?)?)?);
        // Nothing can be checked while the list of results is open.
        let mut picking = first;
        picking.picking = Some(0);
        assert!(change(&written(picking)?)?.is_none());
        Ok(())
    }

    #[test]
    fn asking_first_never_allows_requests_by_itself() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let form = ask(Timestamp::UNIX_EPOCH)?.turn_mode().turn_mode();
        let asked = created(&filled(form)?)?;
        assert!(matches!(
            asked,
            Change::AllowRequests {
                mode: AssistantRequestMode::Standing,
                daily: false,
                ask_first: true,
                ..
            }
        ));
        let text = context.describe(&asked).join("\n");
        for expected in [
            "Ask me each time",
            "only becomes a proposal",
            "at most 5 in any",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(!text.contains("No further grant is needed"));
        let mut row = permission("one", false, Some(0))?;
        row.ask_first = true;
        let text = context.permission(&row).join("\n");
        assert!(text.contains("Scope: Ask me each time"));
        assert!(text.contains("The number counts for any 24 hours"));
        Ok(())
    }

    fn wish(from: &str, state: &str) -> TestResult<AssistantWorkWish> {
        Ok(serde_json::from_value(json!({
            "id": "ef".repeat(32), "revision": 2, "permission": "reviews",
            "group": "travel", "from": from, "to": "two", "purpose": "analysis",
            "brief": "Do this\nat once", "max_tokens": 400, "wall_secs": 60,
            "asked_at": Timestamp::from_second(10)?,
            "expires_at": Timestamp::from_second(1_000)?, "state": state
        }))?)
    }

    #[test]
    fn a_proposal_is_answered_only_while_open_and_over_its_own_assistant() -> TestResult {
        let own = id("one")?;
        for (from, state, writable, answers) in [
            ("one", "open", true, 2),
            ("one", "open", false, 0),
            ("one", "accepted", true, 0),
            ("one", "declined", true, 0),
            ("one", "ended", true, 0),
            ("three", "open", true, 0),
        ] {
            let rows = [wish(from, state)?];
            let (text, options) = context(&own, writable).wishes(&rows, None);
            // The text of an assistant is never shown without its mark.
            let mark = text
                .iter()
                .position(|row| row.contains("Unverified text of"))
                .ok_or("mark")?;
            assert_eq!(text[mark + 1..mark + 3], ["  Do this", "  at once"]);
            assert!(text[0].contains("starts nothing until you accept"));
            let foreign = text.iter().any(|row| row.contains("first select three"));
            assert_eq!(foreign, from == "three");
            let changes = previews(options);
            assert_eq!(changes.len(), answers, "{from} {state}");
            assert!(changes.iter().all(|change| {
                matches!(
                    change,
                    Change::AcceptWish { expected: 2, .. }
                        | Change::DeclineWish { expected: 2, .. }
                )
            }));
        }
        Ok(())
    }

    fn reviewed_grant(shared: serde_json::Value) -> TestResult<Outcome> {
        Ok(Outcome::GrantReview {
            review: "ef".repeat(32),
            review_until: Timestamp::from_second(60)?,
            preview: Box::new(serde_json::from_value(json!({
                "group": "travel", "issuer": "one", "recipient": "two", "kind": "analysis",
                "brief": "Compare both routes", "shared": shared, "max_tokens": 400,
                "wall_secs": 60, "expires_at": Timestamp::from_second(4_000)?,
                "recipient_provider": "example-provider", "recipient_model": "example-model"
            }))?),
        })
    }

    #[test]
    fn a_new_grant_is_confirmed_with_everything_it_shares() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let mut result = contribution(false)?;
        result.group = Some("travel".into());
        result.state = State::Completed;
        result.result = Some(serde_json::from_value(json!("34".repeat(32)))?);
        let form = work(Timestamp::UNIX_EPOCH)?.share(&result);
        let change = created(&written(form)?)?;
        let action = Call::Preview {
            change: change.clone(),
        };
        let review = reviewed_grant(json!([
            {"digest": "12".repeat(32), "bytes": 19}, {"digest": "34".repeat(32)}
        ]))?;
        let until = Instant::now();
        let (text, options) =
            teams_shown(&context, &action, &review, None, until).ok_or("review")?;
        let applies: Vec<_> = options
            .iter()
            .filter(|row| {
                matches!(&row.command,
                    Command::Domain(Domain::Teams(Action::Call { action, until: Some(_), .. }))
                        if matches!(&**action,
                            Call::Apply { change: sent, .. } if *sent == change))
            })
            .collect();
        assert_eq!(applies.len(), 1);
        assert_eq!(calls(&options).len(), 1);
        let summary = applies[0].confirmation.as_deref().ok_or("summary")?;
        assert_eq!(summary, text.join("\n"));
        for expected in [
            "Compare both routes".to_owned(),
            "12".repeat(32),
            "bytes: 19".into(),
            // The second item is the chosen result, and its size is unknown.
            format!("{}: {}, bytes: unknown", "cd".repeat(32), "34".repeat(32)),
            "example-provider".into(),
            "example-model".into(),
            "400".into(),
            "60".into(),
            Timestamp::from_second(4_000)?.to_string(),
            "Without a plan step".into(),
            "starts nothing".into(),
        ] {
            assert!(summary.contains(&expected), "{expected}");
        }
        // A plain review never confirms a grant.
        let plain = Outcome::Review {
            review: "ef".repeat(32),
            review_until: Timestamp::from_second(60)?,
            shared: Vec::new(),
            invalidated: 0,
        };
        assert!(teams_shown(&context, &action, &plain, None, until).is_none());
        let other = Call::Preview {
            change: created(&request("Compare both routes")?)?,
        };
        assert!(teams_shown(&context, &other, &review, None, until).is_none());
        Ok(())
    }

    #[test]
    fn an_accepted_proposal_is_confirmed_with_its_unverified_text() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let action = Call::Preview {
            change: Change::AcceptWish {
                id: "ef".repeat(32),
                expected: 2,
            },
        };
        let review = reviewed_grant(json!([{"digest": "12".repeat(32), "bytes": 19}]))?;
        let (text, _) =
            teams_shown(&context, &action, &review, None, Instant::now()).ok_or("review")?;
        let mark = text
            .iter()
            .position(|row| row.contains("Unverified text of one"))
            .ok_or("mark")?;
        assert_eq!(text[mark + 1], "  Compare both routes");
        assert!(text.iter().any(|row| row.contains("then starts once")));
        Ok(())
    }

    #[test]
    fn an_answer_about_a_grant_never_sends_it_again() -> TestResult {
        let own = id("one")?;
        let context = context(&own, true);
        let change = created(&written(work(Timestamp::UNIX_EPOCH)?)?)?;
        let action = Call::Apply {
            change: change.clone(),
            review: "ef".repeat(32),
            review_until: Timestamp::from_second(60)?,
        };
        let shown = |result: &Outcome| teams_shown(&context, &action, result, None, Instant::now());
        let applies = |options: &[OptionRow]| {
            let sent = calls(options);
            sent.iter().any(|call| matches!(call, Call::Apply { .. }))
        };

        let answer = Outcome::GrantCreated {
            grant: free_grant()?,
            replay: false,
        };
        let (text, options) = shown(&answer).ok_or("created")?;
        assert!(text.iter().any(|row| row.contains("starts nothing")));
        assert!(!applies(&options));
        // The offered request is only a draft with the text of the grant.
        let draft = options.iter().find_map(|row| match &row.command {
            Command::Domain(Domain::Teams(Action::Form { form, check, .. })) => {
                (!check).then_some(form)
            }
            _ => None,
        });
        assert!(matches!(
            draft.map(|form| &**form),
            Some(Form::Request(form)) if form.brief == "Compare both routes"
        ));

        let (text, options) = shown(&Outcome::Protected {}).ok_or("protected")?;
        assert!(text.contains(
            &"  harw uia team --device phone share --instance one --access manage".to_owned()
        ));
        assert!(!applies(&options));

        let conflict = |current_revision| shown(&Outcome::Conflict { current_revision });
        let (text, options) = conflict(Some(1)).ok_or("exists")?;
        assert!(text[0].contains("exists already"));
        assert!(previews(options).is_empty());
        let (text, options) = conflict(None).ok_or("moved")?;
        assert!(text[0].contains("No grant was created"));
        assert!(!applies(&options));
        assert!(previews(options) == [change.clone()]);

        // After a lost answer the same grant can be checked, never applied.
        let (_, options) = context.unconfirmed(&change);
        assert!(!applies(&options));
        assert!(previews(options) == [change]);
        Ok(())
    }

    #[test]
    fn a_grant_without_a_step_hides_its_technical_plan() -> TestResult {
        let own = id("one")?;
        let free = free_grant()?;
        assert!(!free.has_step());
        let (text, options) = context(&own, true).grants(&[free], None, None);
        assert!(text.contains(&"  Without a plan step".to_owned()));
        assert!(!text.iter().any(|row| row.contains("technical-name")));
        assert!(!options.iter().any(|row| {
            matches!(&row.command,
                Command::Domain(Domain::Teams(Action::Call { about: Some(about), .. }))
                    if about.contains("technical-name"))
        }));
        Ok(())
    }

    #[test]
    fn only_a_new_read_or_preview_can_be_unsupported() -> TestResult {
        let change = created(&written(work(Timestamp::UNIX_EPOCH)?)?)?;
        let requests = |ask_first| Call::Requests {
            offset: 0,
            ask_first,
        };
        let preview = Call::Preview {
            change: change.clone(),
        };
        let apply = Call::Apply {
            change,
            review: "ef".repeat(32),
            review_until: Timestamp::from_second(60)?,
        };
        let older = Call::Preview {
            change: created(&request("Compare both routes")?)?,
        };
        for (action, newer) in [
            (requests(true), true),
            (Call::Wishes { offset: 0 }, true),
            (preview, true),
            (requests(false), false),
            (older, false),
            (apply, false),
        ] {
            let error = SdkError::RemoteCall(RemoteCallErrorKind::Protocol);
            assert_eq!(unsupported(&error, &action).is_some(), newer);
            let error = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
            assert!(unsupported(&error, &action).is_none());
        }
        Ok(())
    }
}
