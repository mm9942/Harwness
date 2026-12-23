//! Protection state of the server. The draft is plain local data. Terms and
//! duties are two changes, and only a fresh read followed by a host preview
//! makes one of them confirmable. Nothing is sent twice.

use std::{num::NonZeroU64, time::Instant};

use harw_tui::hosted::personal::slots::{
    Domain,
    defense::{Action, Step, duty, human, severity, title},
};
use harw_types::ImpactSeverity as Severity;
use harwness_sdk::{
    ASSISTANT_DEFENSE_ASSIGNMENTS, AssistantDefenseAction as Call,
    AssistantDefenseAssignment as Assignment, AssistantDefenseChange as Change,
    AssistantDefenseContact, AssistantDefenseDuty as Duty, AssistantDefensePolicy as Policy,
    AssistantDefenseProcessor as Processor, AssistantDefenseReply as Reply,
    AssistantDefenseRequest, AssistantDefenseResult as Outcome, AssistantDefenseScope as Scope,
    AssistantDefenseView, AssistantQuietHours, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde_json::json;

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

const HOUR: u32 = 3_600;
const DAY: u32 = 24 * HOUR;
const CADENCES: [u32; 4] = [900, HOUR, 6 * HOUR, DAY];
const RUNS: [u16; 3] = [24, 72, 288];
const TOKENS: [u32; 3] = [0, 20_000, 100_000];
const PARALLEL: [u8; 4] = [1, 2, 3, 4];
const SEVERITIES: [Severity; 5] = [
    Severity::Info,
    Severity::Low,
    Severity::Medium,
    Severity::High,
    Severity::Critical,
];
/// Minutes after local midnight.
const QUIET: [Option<(u16, u16)>; 3] = [None, Some((22 * 60, 7 * 60)), Some((23 * 60, 6 * 60))];
/// None is the retention of the host, or an end by revocation only.
const SPANS: [Option<u32>; 4] = [None, Some(7 * DAY), Some(30 * DAY), Some(90 * DAY)];
const DUTIES: [Duty; 10] = [
    Duty::Orient,
    Duty::Recommend,
    Duty::Analyze,
    Duty::Recover,
    Duty::Learn,
    Duty::Notify,
    Duty::Correlate,
    Duty::Diagnose,
    Duty::ChatEvidence,
    Duty::Custody,
];

/// The menu entry is only a candidate. The host decides about the release.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && !chat.defense.refused,
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.defense_step(action))
}

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    /// The host has refused the function for this selection.
    refused: bool,
    page: Option<Page>,
    /// Separates two pages with otherwise equal content.
    rendered: u64,
}

/// The page on display. Any other page cannot continue.
struct Page {
    token: String,
    grant: NonZeroU64,
    share: NonZeroU64,
    checked: Timestamp,
    writable: bool,
    view: AssistantDefenseView,
    draft: Option<Draft>,
    pending: Option<Pending>,
}

/// One host preview. It is sent at most once.
struct Pending {
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
}

#[derive(Clone)]
enum Draft {
    Terms(Terms),
    Duties {
        row: usize,
        duties: Vec<Duty>,
        lifetime: Option<u32>,
    },
    Withdraw(usize),
    End(usize),
}

#[derive(Clone)]
struct Terms {
    row: Option<usize>,
    scope: Scope,
    policy: Policy,
    processor: Option<Processor>,
    lifetime: Option<u32>,
}

enum Refusal {
    /// The function is not installed for this device.
    NotOffered,
    /// The owner has not released it for this device.
    NotShared,
}

enum Answer {
    Reply(Box<Reply>, Instant),
    Refused(Refusal),
}

/// Only the refusal of the session itself means a missing function. A refused
/// call on an open session means a missing release.
fn refusal(error: &SdkError) -> Option<Refusal> {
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
        ) => Some(Refusal::NotShared),
        _ => None,
    }
}

/// The next offered value. A stored value outside of them moves to the first.
fn next<T: Copy + PartialEq>(value: T, offered: &[T]) -> T {
    offered
        .iter()
        .position(|item| *item == value)
        .and_then(|at| offered.get(at + 1))
        .or_else(|| offered.first())
        .copied()
        .unwrap_or(value)
}

fn toggle<T: PartialEq>(rows: &mut Vec<T>, item: T) {
    if let Some(at) = rows.iter().position(|row| *row == item) {
        rows.remove(at);
    } else {
        rows.push(item);
    }
}

fn needs_limits(duty: Duty) -> bool {
    match duty {
        Duty::Notify | Duty::Correlate | Duty::Diagnose | Duty::ChatEvidence | Duty::Custody => {
            true
        }
        Duty::Orient | Duty::Recommend | Duty::Analyze | Duty::Recover | Duty::Learn => false,
    }
}

fn defaults() -> Policy {
    Policy {
        cadence_secs: HOUR,
        max_runs: 24,
        max_tokens: 0,
        concurrency: 1,
        contact: AssistantDefenseContact {
            quiet: None,
            min_interval_secs: HOUR,
            severity_floor: Severity::Medium,
        },
        retain_secs: None,
    }
}

/// Offered names, followed by those only the replaced assignment has.
fn names(offered: &[String], kept: Option<&[String]>) -> Vec<String> {
    let mut names = offered.to_vec();
    for name in kept.unwrap_or_default() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// Whole seconds after the host's own check.
fn end(checked: Timestamp, lifetime: u32) -> Option<Timestamp> {
    Timestamp::from_second(checked.as_second().checked_add(i64::from(lifetime))?).ok()
}

/// The longest allowed duration if learning was chosen under a retention
/// period.
fn retained(assignment: &Assignment, duties: &[Duty]) -> Option<u32> {
    assignment
        .policy
        .as_ref()
        .filter(|_| duties.contains(&Duty::Learn))
        .and_then(|policy| policy.retain_secs)
}

impl Terms {
    fn new(row: Option<(usize, &Assignment)>) -> Self {
        let Some((index, assignment)) = row else {
            return Self {
                row: None,
                scope: Scope {
                    rules: Vec::new(),
                    classes: Vec::new(),
                    sources: Vec::new(),
                },
                policy: defaults(),
                processor: None,
                lifetime: None,
            };
        };
        Self {
            row: Some(index),
            scope: assignment.scope.clone(),
            policy: assignment.policy.clone().unwrap_or_else(defaults),
            processor: assignment.processor.clone(),
            lifetime: None,
        }
    }

    fn step(
        &mut self,
        step: &Step,
        rows: &[Vec<String>; 3],
        processors: &[Processor],
        zone: Option<&str>,
    ) -> bool {
        let [rules, classes, sources] = rows;
        let policy = &mut self.policy;
        match step {
            Step::Rule(at) => return pick(&mut self.scope.rules, rules, *at),
            Step::Class(at) => return pick(&mut self.scope.classes, classes, *at),
            Step::Source(at) => return pick(&mut self.scope.sources, sources, *at),
            Step::Cadence => policy.cadence_secs = next(policy.cadence_secs, &CADENCES),
            Step::Runs => policy.max_runs = next(policy.max_runs, &RUNS),
            Step::Tokens => {
                policy.max_tokens = next(policy.max_tokens, &TOKENS);
                if policy.max_tokens == 0 {
                    self.processor = None;
                }
            }
            Step::Parallel => policy.concurrency = next(policy.concurrency, &PARALLEL),
            Step::Interval => {
                policy.contact.min_interval_secs =
                    next(policy.contact.min_interval_secs, &CADENCES);
            }
            Step::Severity => {
                policy.contact.severity_floor = next(policy.contact.severity_floor, &SEVERITIES);
            }
            Step::Quiet => {
                let stored = policy
                    .contact
                    .quiet
                    .as_ref()
                    .map(|quiet| (quiet.from_minute, quiet.until_minute));
                // Without a known zone only the end of the quiet hours is left.
                policy.contact.quiet = zone.and_then(|zone| {
                    next(stored, &QUIET).map(|(from_minute, until_minute)| AssistantQuietHours {
                        time_zone: zone.to_owned(),
                        from_minute,
                        until_minute,
                    })
                });
            }
            Step::Retention => policy.retain_secs = next(policy.retain_secs, &SPANS),
            Step::Processor => {
                let mut offered = vec![None];
                if policy.max_tokens > 0 {
                    offered.extend((0..processors.len()).map(Some));
                }
                let stored = self
                    .processor
                    .as_ref()
                    .and_then(|stored| processors.iter().position(|item| item == stored));
                self.processor = next(stored, &offered).and_then(|at| processors.get(at).cloned());
            }
            Step::Lifetime => self.lifetime = next(self.lifetime, &SPANS),
            _ => return false,
        }
        true
    }
}

fn pick(chosen: &mut Vec<String>, offered: &[String], at: usize) -> bool {
    let Some(name) = offered.get(at) else {
        return false;
    };
    toggle(chosen, name.clone());
    true
}

impl Page {
    fn row(&self, index: usize) -> Option<&Assignment> {
        self.view.assignments.get(index)
    }

    fn names(&self, row: Option<usize>) -> [Vec<String>; 3] {
        let old = row.and_then(|row| self.row(row)).map(|row| &row.scope);
        let choices = &self.view.choices;
        [
            names(&choices.rules, old.map(|old| old.rules.as_slice())),
            names(&choices.classes, old.map(|old| old.classes.as_slice())),
            names(&choices.sources, old.map(|old| old.sources.as_slice())),
        ]
    }

    fn may_create(&self) -> bool {
        let choices = &self.view.choices;
        self.writable
            && self.view.assignments.len() < ASSISTANT_DEFENSE_ASSIGNMENTS
            && !(choices.rules.is_empty() && choices.classes.is_empty())
    }

    /// Applies one local step. False if the page did not offer it.
    fn step(&mut self, step: &Step, zone: Option<&str>) -> bool {
        if !self.writable {
            return false;
        }
        match step {
            Step::New if self.may_create() => {
                self.draft = Some(Draft::Terms(Terms::new(None)));
                return true;
            }
            Step::Terms(at) => {
                let Some(row) = self.row(*at) else {
                    return false;
                };
                self.draft = Some(Draft::Terms(Terms::new(Some((*at, row)))));
                return true;
            }
            Step::Duties(at) => {
                let Some(row) = self.row(*at) else {
                    return false;
                };
                let duties = row
                    .grant
                    .as_ref()
                    .map_or_else(Vec::new, |grant| grant.duties.clone());
                self.draft = Some(Draft::Duties {
                    row: *at,
                    duties,
                    lifetime: None,
                });
                return true;
            }
            _ => {}
        }
        let Some(mut draft) = self.draft.take() else {
            return false;
        };
        let done = match (&mut draft, step) {
            (Draft::Terms(terms), step) => {
                let rows = self.names(terms.row);
                terms.step(step, &rows, &self.view.choices.processors, zone)
            }
            (Draft::Duties { row, duties, .. }, Step::Duty(duty)) => {
                let allowed = self
                    .row(*row)
                    .is_some_and(|row| row.policy.is_some() || !needs_limits(*duty));
                if allowed {
                    toggle(duties, *duty);
                }
                allowed
            }
            (
                Draft::Duties {
                    row,
                    duties,
                    lifetime,
                },
                Step::Lifetime,
            ) => {
                let mut offered = SPANS.to_vec();
                if let Some(keep) = self.row(*row).and_then(|row| retained(row, duties))
                    && !offered.contains(&Some(keep))
                {
                    offered.push(Some(keep));
                }
                *lifetime = next(*lifetime, &offered);
                true
            }
            _ => false,
        };
        self.draft = Some(draft);
        done
    }

    /// The change against a fresh read. None if the rows or names moved.
    fn change(
        &self,
        draft: &Draft,
        fresh: &AssistantDefenseView,
        checked: Timestamp,
    ) -> Option<Change> {
        let current = |index: usize| {
            let old = self.row(index)?;
            fresh
                .assignments
                .iter()
                .find(|row| row.id == old.id && row.revision == old.revision)
        };
        match draft {
            Draft::Terms(terms) => {
                let row = match terms.row {
                    Some(index) => Some(current(index)?),
                    None => None,
                };
                let old = row.map(|row| &row.scope);
                let choices = &fresh.choices;
                let known = |rows: &[String], offered: &[String], kept: Option<&[String]>| {
                    rows.iter().all(|row| {
                        offered.contains(row) || kept.is_some_and(|kept| kept.contains(row))
                    })
                };
                let scope = &terms.scope;
                let processor = terms.processor.as_ref();
                let allowed = scope.valid()
                    && terms.policy.valid()
                    && terms.policy.retain_secs != Some(0)
                    && known(
                        &scope.rules,
                        &choices.rules,
                        old.map(|old| old.rules.as_slice()),
                    )
                    && known(
                        &scope.classes,
                        &choices.classes,
                        old.map(|old| old.classes.as_slice()),
                    )
                    && known(
                        &scope.sources,
                        &choices.sources,
                        old.map(|old| old.sources.as_slice()),
                    )
                    && processor.is_none_or(|processor| {
                        terms.policy.max_tokens > 0 && choices.processors.contains(processor)
                    });
                if !allowed {
                    return None;
                }
                Some(Change::Assign {
                    id: row.map(|row| row.id.clone()),
                    expected: row.map_or(0, |row| row.revision.get()),
                    scope: scope.clone(),
                    policy: terms.policy.clone(),
                    processor: processor.cloned(),
                    expires_at: match terms.lifetime {
                        Some(lifetime) => end(checked, lifetime)?,
                        None => Timestamp::MAX,
                    },
                })
            }
            Draft::Duties {
                row,
                duties,
                lifetime,
            } => {
                let row = current(*row)?;
                // A right never outlives its assignment.
                let expires_at = match lifetime {
                    Some(lifetime) => end(checked, *lifetime)?.min(row.expires_at),
                    None => row.expires_at,
                };
                if row.policy.is_none() && duties.iter().any(|duty| needs_limits(*duty)) {
                    return None;
                }
                if let Some(keep) = retained(row, duties)
                    && expires_at > end(checked, keep)?
                {
                    return None;
                }
                Some(Change::Grant {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    duties: duties.clone(),
                    expires_at,
                })
            }
            Draft::Withdraw(index) => {
                let row = current(*index)?;
                row.grant.as_ref()?;
                Some(Change::Revoke {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
            Draft::End(index) => {
                let row = current(*index)?;
                Some(Change::Unassign {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                })
            }
        }
    }
}

fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn offer(report: &mut Report, token: &str, label: String, step: Step) {
    report.view.options.push(OptionRow {
        label,
        command: Command::Domain(Domain::Defense(Action::Step {
            review: token.to_owned(),
            step,
        })),
        confirmation: None,
    });
}

fn check(chosen: bool, label: &str) -> String {
    format!("[{}] {label}", if chosen { 'x' } else { ' ' })
}

impl Chat {
    /// Also reachable from the read-only list of this assistant's findings.
    pub(in super::super) fn defense_row(&self) -> Option<OptionRow> {
        self.offers(&SLOT).then(|| OptionRow {
            label: title(self.language).to_owned(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        })
    }

    async fn defense_step(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let page = self.defense.page.take();
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let Action::Step { review, step } = action else {
            return self.defense_open().await;
        };
        let mut page = page
            .filter(|page| page.token == review && page.grant == grant)
            .ok_or(CHANGED)?;
        let draft = match step {
            Step::Confirm => {
                let pending = page.pending.take().ok_or(CHANGED)?;
                return self.defense_apply(&page, pending).await;
            }
            Step::Check => page.draft.take().ok_or(CHANGED)?,
            Step::Withdraw(at) => Draft::Withdraw(at),
            Step::End(at) => Draft::End(at),
            step => {
                let zone = jiff::tz::TimeZone::system();
                if !page.step(&step, zone.iana_name()) {
                    return Err(CHANGED.into());
                }
                return self.defense_page(page);
            }
        };
        if !page.writable {
            return Err(CHANGED.into());
        }
        self.defense_check(page, draft).await
    }

    /// One exchange. After a sent confirmation every failure is unconfirmed.
    async fn defense_call(
        &self,
        share: Option<NonZeroU64>,
        action: Call,
        until: Option<Instant>,
    ) -> Result<Answer, String> {
        let selected = self.selected()?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let request = AssistantDefenseRequest {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision: share,
            action,
        };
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
        if start >= deadline {
            return Err(CHANGED.into());
        }
        let call = self.client.defense_if_current(
            &self.selection,
            grant,
            share,
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) if !writes => {
                let refused = refusal(&error).ok_or(failure)?;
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
        Ok(Answer::Reply(Box::new(reply), start))
    }

    async fn defense_open(&mut self) -> Result<Report, String> {
        let reply = match self.defense_call(None, Call::Inspect {}, None).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
        };
        let Outcome::View { view } = reply.result else {
            return Err(UNAVAILABLE.into());
        };
        self.defense_page(Page {
            token: String::new(),
            grant: reply.grant_revision,
            share: reply.sharing_revision,
            checked: reply.checked_at,
            writable: reply.writable,
            view: *view,
            draft: None,
            pending: None,
        })
    }

    /// Reads again and previews only against the unchanged state.
    async fn defense_check(&mut self, page: Page, draft: Draft) -> Result<Report, String> {
        let fresh = match self.defense_call(None, Call::Inspect {}, None).await? {
            Answer::Reply(reply, _) => *reply,
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
        };
        let Outcome::View { view } = fresh.result else {
            return Err(UNAVAILABLE.into());
        };
        let change = (fresh.sharing_revision == page.share && fresh.writable)
            .then(|| page.change(&draft, &view, fresh.checked_at))
            .flatten();
        let Some(change) = change else {
            return self.defense_notice("changed", self.defense_changed().into());
        };
        let action = Call::Preview {
            change: change.clone(),
        };
        let (reply, start) = match self
            .defense_call(Some(fresh.sharing_revision), action, None)
            .await?
        {
            Answer::Reply(reply, start) => (*reply, start),
            Answer::Refused(refusal) => return self.defense_refused(&refusal),
        };
        let (review, review_until) = match reply.result {
            Outcome::Review {
                review,
                review_until,
            } => (review, review_until),
            result => return self.defense_outcome(result),
        };
        let until =
            projection_deadline(start, reply.checked_at, reply.expires_at.min(review_until))?;
        // Only a review shortens the page. A form keeps the permission time.
        let until = self.valid_until.map_or(until, |lease| lease.min(until));
        self.valid_until = Some(until);
        self.defense_page(Page {
            token: String::new(),
            grant: reply.grant_revision,
            share: reply.sharing_revision,
            checked: reply.checked_at,
            writable: reply.writable,
            view: *view,
            draft: None,
            pending: Some(Pending {
                change,
                review,
                review_until,
                until,
            }),
        })
    }

    async fn defense_apply(&mut self, page: &Page, pending: Pending) -> Result<Report, String> {
        let action = Call::Apply {
            change: pending.change,
            review: pending.review,
            review_until: pending.review_until,
        };
        match self
            .defense_call(Some(page.share), action, Some(pending.until))
            .await?
        {
            Answer::Reply(reply, _) => self.defense_outcome(reply.result),
            Answer::Refused(_) => Err(UNAVAILABLE.into()),
        }
    }

    fn defense_changed(&self) -> &'static str {
        self.label(
            "uia_defense.changed",
            "The state on the server has changed. Nothing was sent. Open it again.",
        )
    }

    /// One sentence and the way back to a fresh read.
    fn defense_notice(&self, status: &str, text: String) -> Result<Report, String> {
        let mut report = self.report(title(self.language), json!({ "status": status }))?;
        report.view.rows.push(text);
        report.view.options.push(OptionRow {
            label: self.label("uia_defense.refresh", "Read again").into(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        });
        Ok(report)
    }

    fn defense_outcome(&self, result: Outcome) -> Result<Report, String> {
        match result {
            Outcome::Applied { replay: false, .. } => self.defense_notice(
                "applied",
                self.label("personal.review_done", "Change saved").into(),
            ),
            Outcome::Applied { replay: true, .. } => self.defense_notice(
                "applied",
                self.label(
                    "uia_defense.applied_before",
                    "This change was already saved.",
                )
                .into(),
            ),
            Outcome::Overlap { display_name, .. } => self.defense_notice(
                "overlap",
                self.translated(
                    "uia_defense.overlap",
                    "{name} already accompanies some of these findings. Nothing was changed.",
                    &[("name", &display_name)],
                ),
            ),
            Outcome::Conflict {} => self.defense_notice(
                "conflict",
                self.label(
                    "personal.review_changed",
                    "Revision changed. Reopen the current view.",
                )
                .into(),
            ),
            Outcome::Protected {} => self.defense_notice(
                "protected",
                self.label(
                    "uia_defense.protected",
                    "The server cannot verify its protection data, or its rules do not allow this. Nothing was changed.",
                )
                .into(),
            ),
            Outcome::View { .. } | Outcome::Review { .. } | Outcome::Work { .. } => {
                Err(UNAVAILABLE.into())
            }
        }
    }

    /// An error would drop the selection, although the chat itself still works.
    fn defense_refused(&mut self, refusal: &Refusal) -> Result<Report, String> {
        match refusal {
            Refusal::NotOffered => {
                self.defense.refused = true;
                let mut report =
                    self.report(title(self.language), json!({ "status": "not_offered" }))?;
                report.view.rows.push(
                    self.label(
                        "uia_defense.not_offered",
                        "This server does not offer this function to this device. The server needs a harw version with server protection and a running gateway. This device must be an owner device with chat access.",
                    )
                    .into(),
                );
                Ok(report)
            }
            Refusal::NotShared => {
                let mut report = self.defense_notice(
                    "not_shared",
                    self.label(
                        "uia_defense.not_shared",
                        "This function is not enabled for this device. Run this on the server, check the preview, then repeat it with the --confirm value shown:",
                    )
                    .into(),
                )?;
                report.view.rows.push(self.defense_command()?);
                report.view.rows.push(
                    self.label(
                        "uia_defense.share_modes",
                        "With “read” instead of “manage” this device can only view. With “off” the access ends.",
                    )
                    .into(),
                );
                Ok(report)
            }
        }
    }

    /// Runs on the server only. It is shown and never executed here.
    fn defense_command(&self) -> Result<String, String> {
        Ok(format!(
            "harw dod assistant --owner-device {} --instance {} share --access manage",
            self.source.enrollment.local.node_id().as_str(),
            self.selected()?.instance.key.instance_id.as_str(),
        ))
    }

    fn defense_span(&self, secs: u32) -> String {
        let (key, english, count) = if secs > 0 && secs.is_multiple_of(DAY) && secs > DAY {
            ("uia_defense.days", "{count} days", secs / DAY)
        } else if secs > 0 && secs.is_multiple_of(HOUR) {
            ("uia_defense.hours", "{count} h", secs / HOUR)
        } else if secs > 0 && secs.is_multiple_of(60) {
            ("uia_defense.minutes", "{count} min", secs / 60)
        } else {
            ("uia_defense.seconds", "{count} s", secs)
        };
        self.translated(key, english, &[("count", &count.to_string())])
    }

    fn defense_until(&self, end: Timestamp) -> String {
        if end == Timestamp::MAX {
            self.label("uia_defense.until_revoked", "Until revoked")
                .to_owned()
        } else {
            end.to_string()
        }
    }

    fn defense_scope(&self, scope: &Scope, lines: &mut Vec<String>) {
        let rules = self.label("uia_defense.rules", "Rules");
        let classes = self.label("uia_defense.classes", "Kinds of findings");
        let sources = self.label("uia_defense.sources", "Sources");
        for (label, rows) in [(rules, &scope.rules), (classes, &scope.classes)] {
            if !rows.is_empty() {
                lines.push(format!("{label}: {}", rows.join(", ")));
            }
        }
        let names = if scope.sources.is_empty() {
            self.label("uia_defense.sources_all", "All sources")
                .to_owned()
        } else {
            scope.sources.join(", ")
        };
        lines.push(format!("{sources}: {names}"));
    }

    /// Every limit with the step that moves it on.
    fn defense_limits(&self, policy: &Policy) -> [(Step, String); 8] {
        let contact = &policy.contact;
        let tokens = if policy.max_tokens == 0 {
            self.label("uia_defense.tokens_none", "0 · No model is used")
                .to_owned()
        } else {
            policy.max_tokens.to_string()
        };
        let quiet = contact.quiet.as_ref().map_or_else(
            || self.label("uia_defense.nothing", "None").to_owned(),
            |quiet| {
                format!(
                    "{}–{} · {}",
                    clock(quiet.from_minute),
                    clock(quiet.until_minute),
                    quiet.time_zone
                )
            },
        );
        let retention = policy.retain_secs.map_or_else(
            || {
                self.label("uia_defense.retention_host", "As set on the server")
                    .to_owned()
            },
            |secs| self.defense_span(secs),
        );
        let row = |step, label: &str, value: String| (step, format!("{label}: {value}"));
        [
            row(
                Step::Cadence,
                self.label("uia_defense.cadence", "Time between two checks"),
                self.defense_span(policy.cadence_secs),
            ),
            row(
                Step::Runs,
                self.label("uia_defense.runs", "Checks in total until new terms"),
                policy.max_runs.to_string(),
            ),
            row(
                Step::Tokens,
                self.label("uia_defense.tokens", "Tokens in total until new terms"),
                tokens,
            ),
            row(
                Step::Parallel,
                self.label("uia_defense.parallel", "Checks at the same time"),
                policy.concurrency.to_string(),
            ),
            row(
                Step::Interval,
                self.label("uia_defense.interval", "Time between optional messages"),
                self.defense_span(contact.min_interval_secs),
            ),
            row(
                Step::Severity,
                self.label(
                    "uia_defense.severity",
                    "Optional messages from this severity",
                ),
                severity(self.language, contact.severity_floor).to_owned(),
            ),
            row(
                Step::Quiet,
                self.label("uia_defense.quiet", "Quiet hours"),
                quiet,
            ),
            row(
                Step::Retention,
                self.label("uia_defense.retention", "Retention period"),
                retention,
            ),
        ]
    }

    fn defense_processor(&self, processor: Option<&Processor>) -> String {
        let label = self.label("uia_defense.processor", "Processing");
        processor.map_or_else(
            || {
                format!(
                    "{label}: {}",
                    self.label(
                        "uia_defense.processor_local",
                        "Local, without a model. The data stays on this server.",
                    )
                )
            },
            |processor| {
                format!(
                    "{label}: {} · {} · {}",
                    processor.route,
                    processor.model,
                    self.translated(
                        "uia_defense.destination",
                        "Data goes to {place}",
                        &[("place", &processor.destination)],
                    )
                )
            },
        )
    }

    fn defense_duties(&self, duties: &[Duty]) -> String {
        if duties.is_empty() {
            return self
                .label("uia_defense.observe_only", "Observe only")
                .to_owned();
        }
        let names: Vec<_> = duties
            .iter()
            .map(|item| duty(self.language, *item))
            .collect();
        names.join(", ")
    }

    fn defense_number(&self, index: usize) -> String {
        self.translated(
            "uia_defense.assignment",
            "Assignment {number}",
            &[("number", &(index + 1).to_string())],
        )
    }

    fn defense_assignment(&self, index: usize, row: &Assignment) -> String {
        let ends = self.label("uia_defense.end", "Ends");
        let mut lines = vec![self.defense_number(index)];
        self.defense_scope(&row.scope, &mut lines);
        if let Some(policy) = &row.policy {
            lines.extend(self.defense_limits(policy).map(|(_, text)| text));
        } else {
            lines.push(
                self.label(
                    "uia_defense.older",
                    "Older assignment without stored limits. A change starts from the default values.",
                )
                .into(),
            );
        }
        lines.push(self.defense_processor(row.processor.as_ref()));
        lines.push(format!("{ends}: {}", self.defense_until(row.expires_at)));
        if let Some(grant) = &row.grant {
            lines.push(format!(
                "{}: {} · {ends}: {}",
                self.label("uia_defense.effective", "Effective duties"),
                self.defense_duties(&grant.duties),
                self.defense_until(grant.expires_at)
            ));
        } else {
            lines.push(
                self.label(
                    "uia_defense.no_grant",
                    "No duties granted. The assistant has no rights on these findings.",
                )
                .into(),
            );
        }
        lines.join("\n")
    }

    /// Exactly the previewed change, never the draft.
    fn defense_summary(&self, view: &AssistantDefenseView, change: &Change) -> String {
        let ends = self.label("uia_defense.end", "Ends");
        let (id, action) = match change {
            Change::Assign { id: None, .. } => {
                (None, self.label("uia_defense.new", "New assignment"))
            }
            Change::Assign { id, .. } => (
                id.as_ref(),
                self.label("uia_defense.change_terms", "Change terms"),
            ),
            Change::Grant { id, .. } => (
                Some(id),
                self.label("uia_defense.change_duties", "Change duties"),
            ),
            Change::Revoke { id, .. } => (
                Some(id),
                self.label("uia_defense.withdraw", "Withdraw all duties"),
            ),
            Change::Unassign { id, .. } => (
                Some(id),
                self.label("uia_defense.unassign", "End assignment"),
            ),
        };
        let row = id.and_then(|id| {
            view.assignments
                .iter()
                .enumerate()
                .find(|(_, row)| row.id == *id)
        });
        let mut lines = vec![row.map_or_else(
            || action.to_owned(),
            |(index, _)| format!("{} · {action}", self.defense_number(index)),
        )];
        match change {
            Change::Assign {
                scope,
                policy,
                processor,
                expires_at,
                ..
            } => {
                self.defense_scope(scope, &mut lines);
                lines.extend(self.defense_limits(policy).map(|(_, text)| text));
                lines.push(self.defense_processor(processor.as_ref()));
                lines.push(format!("{ends}: {}", self.defense_until(*expires_at)));
                lines.push(self.defense_ends_duties().into());
            }
            Change::Grant {
                duties, expires_at, ..
            } => {
                if let Some((_, row)) = row {
                    self.defense_scope(&row.scope, &mut lines);
                }
                lines.push(self.defense_duties(duties));
                lines.push(format!("{ends}: {}", self.defense_until(*expires_at)));
                lines.push(self.defense_replaces().into());
            }
            Change::Revoke { .. } => lines.push(
                self.label(
                    "uia_defense.withdraw_effect",
                    "The assignment stays, but the assistant loses all rights on these findings.",
                )
                .into(),
            ),
            Change::Unassign { .. } => lines.push(
                self.label(
                    "uia_defense.unassign_effect",
                    "The assignment and all of its duties end.",
                )
                .into(),
            ),
        }
        lines.join("\n")
    }

    fn defense_ends_duties(&self) -> &'static str {
        self.label(
            "uia_defense.ends_duties",
            "This grants no rights and ends all earlier duties. You choose duties in a second step.",
        )
    }

    fn defense_replaces(&self) -> &'static str {
        self.label(
            "uia_defense.replaces_duties",
            "These duties replace all earlier ones.",
        )
    }

    /// Renders the page under a new token and keeps it as the only current one.
    fn defense_page(&mut self, mut page: Page) -> Result<Report, String> {
        self.defense.rendered = self.defense.rendered.checked_add(1).ok_or(CHANGED)?;
        page.token = digest(&(
            "harw.cli.defense/v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            page.grant,
            page.share,
            page.checked,
            self.defense.rendered,
        ))?;
        let status = match (&page.pending, &page.draft) {
            (Some(_), _) => "review",
            (None, Some(_)) => "draft",
            (None, None) => "view",
        };
        let mut report = self.report(
            title(self.language),
            json!({
                "status": status, "assignments": page.view.assignments.len(),
                "writable": page.writable, "checked_at": page.checked,
            }),
        )?;
        match (&page.pending, &page.draft) {
            (Some(pending), _) => self.defense_review(&mut report, &page, pending),
            (None, Some(Draft::Terms(terms))) => self.defense_terms(&mut report, &page, terms),
            (
                None,
                Some(Draft::Duties {
                    row,
                    duties,
                    lifetime,
                }),
            ) => {
                let assignment = page.row(*row).ok_or(CHANGED)?;
                self.defense_duty_form(
                    &mut report,
                    &page.token,
                    (*row, assignment),
                    duties,
                    *lifetime,
                );
            }
            (None, Some(Draft::Withdraw(_) | Draft::End(_))) => return Err(CHANGED.into()),
            (None, None) => self.defense_overview(&mut report, &page)?,
        }
        report.view.options.push(OptionRow {
            label: self.label("uia_defense.refresh", "Read again").into(),
            command: Command::Domain(Domain::Defense(Action::Open)),
            confirmation: None,
        });
        self.defense.page = Some(page);
        Ok(report)
    }

    fn defense_overview(&self, report: &mut Report, page: &Page) -> Result<(), String> {
        if page.view.assignments.is_empty() {
            report.view.rows.push(
                self.label(
                    "uia_defense.none_assigned",
                    "No assistant assignment. This assistant does not accompany any security findings.",
                )
                .into(),
            );
        }
        for (index, row) in page.view.assignments.iter().enumerate() {
            report.view.rows.push(self.defense_assignment(index, row));
        }
        if !page.view.assignments.is_empty() {
            report.view.rows.push(self.defense_mandatory().into());
        }
        let mut only = vec![
            self.label(
                "uia_defense.human_only",
                "Only you can do this. No assistant receives these rights:",
            )
            .to_owned(),
        ];
        only.extend(
            page.view
                .human_only
                .iter()
                .map(|action| format!("– {}", human(self.language, *action))),
        );
        report.view.rows.push(only.join("\n"));
        if !page.writable {
            report.view.rows.push(format!(
                "{}\n{}",
                self.label(
                    "uia_defense.read_only",
                    "View only. To allow changes from this device, run this on the server and confirm its preview:",
                ),
                self.defense_command()?
            ));
            return Ok(());
        }
        if page.may_create() {
            let label = self.label("uia_defense.new", "New assignment");
            offer(report, &page.token, label.into(), Step::New);
        }
        for (index, row) in page.view.assignments.iter().enumerate() {
            let number = self.defense_number(index);
            let mut add = |label: &str, step| {
                offer(report, &page.token, format!("{number} · {label}"), step);
            };
            add(
                self.label("uia_defense.change_terms", "Change terms"),
                Step::Terms(index),
            );
            add(
                self.label("uia_defense.change_duties", "Change duties"),
                Step::Duties(index),
            );
            if row.grant.is_some() {
                add(
                    self.label("uia_defense.withdraw", "Withdraw all duties"),
                    Step::Withdraw(index),
                );
            }
            add(
                self.label("uia_defense.unassign", "End assignment"),
                Step::End(index),
            );
        }
        Ok(())
    }

    fn defense_mandatory(&self) -> &'static str {
        self.label(
            "uia_defense.mandatory",
            "Mandatory alerts always arrive. These limits do not apply to them.",
        )
    }

    fn defense_terms(&self, report: &mut Report, page: &Page, terms: &Terms) {
        let heading = terms.row.map_or_else(
            || self.label("uia_defense.new", "New assignment").to_owned(),
            |index| {
                format!(
                    "{} · {}",
                    self.defense_number(index),
                    self.label("uia_defense.change_terms", "Change terms")
                )
            },
        );
        report.view.rows.push(heading);
        if terms
            .row
            .and_then(|index| page.row(index))
            .is_some_and(|row| row.policy.is_none())
        {
            report.view.rows.push(
                self.label(
                    "uia_defense.older",
                    "Older assignment without stored limits. A change starts from the default values.",
                )
                .into(),
            );
        }
        report.view.rows.push(self.defense_ends_duties().into());
        report.view.rows.push(self.defense_mandatory().into());
        let token = &page.token;
        let [rules, classes, sources] = page.names(terms.row);
        let groups: [(&str, &[String], &[String], fn(usize) -> Step); 3] = [
            (
                self.label("uia_defense.rules", "Rules"),
                &rules,
                &terms.scope.rules,
                Step::Rule,
            ),
            (
                self.label("uia_defense.classes", "Kinds of findings"),
                &classes,
                &terms.scope.classes,
                Step::Class,
            ),
            (
                self.label("uia_defense.sources", "Sources"),
                &sources,
                &terms.scope.sources,
                Step::Source,
            ),
        ];
        for (label, offered, chosen, step) in groups {
            for (index, name) in offered.iter().enumerate() {
                let text = check(chosen.contains(name), &format!("{label} · {name}"));
                offer(report, token, text, step(index));
            }
        }
        if terms.scope.sources.is_empty() {
            report.view.rows.push(format!(
                "{}: {}",
                self.label("uia_defense.sources", "Sources"),
                self.label("uia_defense.sources_all", "All sources")
            ));
        }
        for (step, text) in self.defense_limits(&terms.policy) {
            offer(report, token, text, step);
        }
        let processor = self.defense_processor(terms.processor.as_ref());
        if page.view.choices.processors.is_empty() || terms.policy.max_tokens == 0 {
            report.view.rows.push(processor);
        } else {
            offer(report, token, processor, Step::Processor);
        }
        let end = terms.lifetime.map_or_else(
            || self.defense_until(Timestamp::MAX),
            |secs| self.defense_span(secs),
        );
        self.defense_end(report, token, &end);
        if terms.scope.valid() {
            self.defense_check_row(report, token);
        } else {
            report.view.rows.push(
                self.label(
                    "uia_defense.incomplete",
                    "Choose at least one rule or kind of finding and at most 16 per list.",
                )
                .into(),
            );
        }
    }

    fn defense_end(&self, report: &mut Report, token: &str, value: &str) {
        let label = self.label("uia_defense.end", "Ends");
        offer(report, token, format!("{label}: {value}"), Step::Lifetime);
    }

    fn defense_check_row(&self, report: &mut Report, token: &str) {
        let label = self.label("uia_defense.check", "Check on the server");
        offer(report, token, label.into(), Step::Check);
    }

    fn defense_duty_form(
        &self,
        report: &mut Report,
        token: &str,
        (index, row): (usize, &Assignment),
        duties: &[Duty],
        lifetime: Option<u32>,
    ) {
        let mut lines = vec![format!(
            "{} · {}",
            self.defense_number(index),
            self.label("uia_defense.change_duties", "Change duties")
        )];
        self.defense_scope(&row.scope, &mut lines);
        lines.push(format!(
            "{}: {}",
            self.label("uia_defense.end", "Ends"),
            self.defense_until(row.expires_at)
        ));
        report.view.rows.push(lines.join("\n"));
        report.view.rows.push(self.defense_replaces().into());
        if row.policy.is_none() {
            report.view.rows.push(
                self.label(
                    "uia_defense.older_duties",
                    "Some duties need stored limits. Save new terms first to offer them.",
                )
                .into(),
            );
        }
        for item in DUTIES {
            if row.policy.is_some() || !needs_limits(item) {
                let text = check(duties.contains(&item), duty(self.language, item));
                offer(report, token, text, Step::Duty(item));
            }
        }
        if duties.is_empty() {
            report.view.rows.push(self.defense_duties(duties));
        }
        let end = lifetime.map_or_else(
            || {
                if row.expires_at == Timestamp::MAX {
                    self.defense_until(row.expires_at)
                } else {
                    self.label(
                        "uia_defense.with_assignment",
                        "Together with the assignment",
                    )
                    .to_owned()
                }
            },
            |secs| self.defense_span(secs),
        );
        self.defense_end(report, token, &end);
        // An assignment that ends sooner is compared after the fresh read.
        let blocked = retained(row, duties).filter(|keep| match lifetime {
            Some(secs) => secs > *keep,
            None => row.expires_at == Timestamp::MAX,
        });
        if let Some(keep) = blocked {
            report.view.rows.push(self.translated(
                "uia_defense.learn_retention",
                "Learning must end within the retention period. Choose an end of at most {span}.",
                &[("span", &self.defense_span(keep))],
            ));
        } else {
            self.defense_check_row(report, token);
        }
    }

    fn defense_review(&self, report: &mut Report, page: &Page, pending: &Pending) {
        let summary = self.defense_summary(&page.view, &pending.change);
        let apply = self.label("personal.review_apply", "Apply");
        report.view.rows.push(summary.clone());
        report.view.rows.push(self.translated(
            "uia_defense.confirm_until",
            "Confirm by {time}",
            &[("time", &pending.review_until.to_string())],
        ));
        report.view.options.push(OptionRow {
            label: apply.into(),
            command: Command::Domain(Domain::Defense(Action::Step {
                review: page.token.clone(),
                step: Step::Confirm,
            })),
            confirmation: Some(format!("{summary}\n\n{apply}?")),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harwness_sdk::{AssistantDefenseChoices, AssistantDefenseGrant, AssistantHumanAction};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn assignment(policy: Option<Policy>, expires_at: Timestamp) -> Assignment {
        Assignment {
            id: "ab".repeat(32),
            revision: NonZeroU64::MIN.saturating_add(3),
            scope: Scope {
                rules: vec!["kept.rule".into()],
                classes: Vec::new(),
                sources: Vec::new(),
            },
            policy,
            processor: None,
            expires_at,
            grant: None,
        }
    }

    fn page(rows: Vec<Assignment>) -> Result<Page, jiff::Error> {
        Ok(Page {
            token: "current".into(),
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            // The host clock is deliberately not on a whole second.
            checked: Timestamp::from_millisecond(5_000_250)?,
            writable: true,
            view: AssistantDefenseView {
                assignments: rows,
                choices: AssistantDefenseChoices {
                    rules: (0..20).map(|index| format!("rule.{index}")).collect(),
                    classes: vec!["egress".into()],
                    sources: Vec::new(),
                    processors: Vec::new(),
                },
                human_only: AssistantHumanAction::ALL.to_vec(),
            },
            draft: None,
            pending: None,
        })
    }

    fn planned(page: &Page) -> Option<Change> {
        page.change(page.draft.as_ref()?, &page.view, page.checked)
    }

    #[test]
    fn stored_values_stay_until_changed_and_then_follow_the_offers() {
        assert_eq!(next(900, &CADENCES), HOUR);
        assert_eq!(next(DAY, &CADENCES), 900);
        assert_eq!(next(1_234, &CADENCES), 900);
        assert_eq!(next(Some(1), &SPANS), None);
        assert_eq!(next(7, &[]), 7);
        assert_eq!(next(Severity::Critical, &SEVERITIES), Severity::Info);
        let mut terms = Terms::new(None);
        let none = [Vec::new(), Vec::new(), Vec::new()];
        assert!(terms.step(&Step::Quiet, &none, &[], None));
        assert!(terms.policy.contact.quiet.is_none());
        assert!(terms.step(&Step::Quiet, &none, &[], Some("Europe/Berlin")));
        assert!(terms.policy.valid() && terms.policy.contact.quiet.is_some());
        // Without an offered processor only the local handling is left.
        assert!(terms.step(&Step::Tokens, &none, &[], None));
        assert!(terms.step(&Step::Processor, &none, &[], None));
        assert!(terms.processor.is_none());
    }

    #[test]
    fn a_new_assignment_is_unlimited_and_needs_an_offered_name() -> TestResult {
        let mut page = page(Vec::new())?;
        assert!(page.step(&Step::New, None));
        assert!(planned(&page).is_none(), "nothing chosen");
        assert!(!page.step(&Step::Rule(99), None));
        assert!(page.step(&Step::Rule(0), None));
        assert!(matches!(
            planned(&page),
            Some(Change::Assign { id: None, expected: 0, expires_at, .. })
                if expires_at == Timestamp::MAX
        ));
        assert!(page.step(&Step::Lifetime, None));
        assert!(matches!(
            planned(&page),
            Some(Change::Assign { expires_at, .. })
                if expires_at == Timestamp::from_second(5_000 + i64::from(7 * DAY))?
        ));
        for index in 1..17 {
            assert!(page.step(&Step::Rule(index), None));
        }
        assert!(planned(&page).is_none(), "more than 16 names");
        Ok(())
    }

    #[test]
    fn a_changed_host_state_never_merges_into_the_draft() -> TestResult {
        let mut page = page(vec![assignment(Some(defaults()), Timestamp::MAX)])?;
        assert!(page.step(&Step::Terms(0), None));
        // The own name stays usable although the host no longer offers it.
        assert!(matches!(
            planned(&page),
            Some(Change::Assign {
                id: Some(_),
                expected: 4,
                ..
            })
        ));
        let draft = page.draft.clone().ok_or("draft")?;
        let mut fresh = page.view.clone();
        if let Some(row) = fresh.assignments.first_mut() {
            row.revision = row.revision.saturating_add(1);
        }
        assert!(page.change(&draft, &fresh, page.checked).is_none());
        fresh.assignments.clear();
        assert!(page.change(&draft, &fresh, page.checked).is_none());
        assert!(!page.step(&Step::Terms(1), None));
        page.writable = false;
        assert!(!page.step(&Step::Terms(0), None));
        Ok(())
    }

    #[test]
    fn duties_end_with_the_assignment_and_learning_with_the_retention() -> TestResult {
        let last = Timestamp::from_second(5_000 + i64::from(DAY))?;
        let mut limited = page(vec![assignment(Some(defaults()), last)])?;
        assert!(limited.step(&Step::Duties(0), None));
        for _ in 0..2 {
            assert!(matches!(
                planned(&limited),
                Some(Change::Grant { expires_at, expected: 4, .. }) if expires_at == last
            ));
            assert!(limited.step(&Step::Lifetime, None));
        }
        let mut policy = defaults();
        policy.retain_secs = Some(2 * DAY);
        let mut retained = page(vec![assignment(Some(policy), Timestamp::MAX)])?;
        assert!(retained.step(&Step::Duties(0), None));
        assert!(retained.step(&Step::Duty(Duty::Learn), None));
        assert!(planned(&retained).is_none());
        // 7, 30 and 90 days are too long. The retention period itself fits.
        for _ in 0..3 {
            assert!(retained.step(&Step::Lifetime, None));
            assert!(planned(&retained).is_none());
        }
        assert!(retained.step(&Step::Lifetime, None));
        assert!(planned(&retained).is_some());
        Ok(())
    }

    #[test]
    fn an_older_assignment_offers_no_duty_that_needs_limits() -> TestResult {
        let mut page = page(vec![assignment(None, Timestamp::MAX)])?;
        assert!(page.step(&Step::Duties(0), None));
        for duty in DUTIES {
            assert_eq!(page.step(&Step::Duty(duty), None), !needs_limits(duty));
        }
        assert!(planned(&page).is_some());
        Ok(())
    }

    #[test]
    fn withdrawing_needs_a_grant_and_no_choices() -> TestResult {
        let mut page = page(vec![assignment(None, Timestamp::MAX)])?;
        page.view.choices.rules.clear();
        page.view.choices.classes.clear();
        assert!(!page.may_create());
        let change = |page: &Page, draft| page.change(&draft, &page.view, page.checked);
        assert!(change(&page, Draft::Withdraw(0)).is_none());
        assert!(matches!(
            change(&page, Draft::End(0)),
            Some(Change::Unassign { expected: 4, .. })
        ));
        if let Some(row) = page.view.assignments.first_mut() {
            row.grant = Some(AssistantDefenseGrant {
                revision: NonZeroU64::MIN,
                duties: Vec::new(),
                expires_at: Timestamp::MAX,
            });
        }
        assert!(matches!(
            change(&page, Draft::Withdraw(0)),
            Some(Change::Revoke { expected: 4, .. })
        ));
        assert!(change(&page, Draft::Withdraw(1)).is_none());
        Ok(())
    }

    #[test]
    fn only_a_refused_release_is_told_apart_from_other_failures() {
        for kind in [
            RemoteCallErrorKind::AuthorityRevoked,
            RemoteCallErrorKind::AuthorityDenied,
        ] {
            assert!(matches!(
                refusal(&SdkError::RemoteCall(kind)),
                Some(Refusal::NotShared)
            ));
        }
        for kind in [RemoteCallErrorKind::Transport, RemoteCallErrorKind::Busy] {
            assert!(refusal(&SdkError::RemoteCall(kind)).is_none());
        }
    }
}
