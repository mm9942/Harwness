//! Requests for device access as a question in the terminal.
//!
//! The chat asks its [`AccessSource`] for open requests right after the start
//! and then once a minute, in a task of its own. A request is shown only while
//! the caller says the chat is idle. Nothing typed by accident can approve:
//! "Later" comes first and is preselected, every step waits until it could be
//! read, and one decision needs a review by the host and a second confirmation.
//!
//! A decision is sent exactly once. After any uncertain answer only the state
//! of the request is read again. "Later" hides one revision until the next
//! start of the TUI; nothing is stored.
//!
//! Neither device IDs and names nor host errors reach a log.

use std::num::NonZeroU64;
use std::rc::Rc;

use crossterm::event::KeyEventKind;
use harw_config::UiLanguage;
use harw_protocol::device_access::{
    Approval, AssistantAccess, Choice, Command, End, FailureCode, Kind, MAX_ROWS, Reply, RequestId,
    Row, State, Term,
};
use harw_protocol::uia::AssistantCapability;
use harw_protocol::{PortError, PortFuture};
use harw_types::{ContentDigest, PermissionTier};
use ratatui::buffer::Buffer;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::*;
use crate::dialog_frame::{MIN_LAYOUT_HEIGHT, MIN_LAYOUT_WIDTH};
use crate::sanitize::sanitize_inline;

/// Time between the end of one check and the next.
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(12);
/// Most pages of one check.
const MAX_PAGES: usize = 5;
const DAY: u32 = 86_400;
/// What the owner can choose besides the suggested duration.
const TERMS: [Term; 6] = [
    Term::Seconds(DAY),
    Term::Seconds(7 * DAY),
    Term::Seconds(30 * DAY),
    Term::Seconds(90 * DAY),
    Term::Seconds(365 * DAY),
    Term::UntilRevoked,
];
/// The role Owner is never given here.
const ROLES: [PermissionTier; 3] = [
    PermissionTier::Observer,
    PermissionTier::Operator,
    PermissionTier::Maintainer,
];

/// Where the requests for device access are kept: the gateway of the current
/// connection or the one on this machine. It checks every right itself.
pub trait AccessSource: Send + Sync {
    fn call(&self, command: Command) -> PortFuture<'_, Reply>;
}

/// The prompt of one chat loop.
#[derive(Default)]
pub(crate) struct AccessPrompt {
    source: Option<Arc<dyn AccessSource>>,
    waker: Option<FrameRequester>,
    check: Option<Check>,
    /// False: the next check runs at once instead of after the interval.
    checked: bool,
    /// Open requests of the last successful check, in the host's order.
    rows: Vec<Row>,
    later: HashSet<(RequestId, NonZeroU64)>,
    /// Requests of the current row of questions that are already answered.
    answered: usize,
    asking: Option<Asking>,
    act: Option<Act>,
    follow: Vec<Follow>,
    /// Requests this chat sent a decision for. Their end is its own result.
    sent: HashSet<RequestId>,
}

enum Check {
    Wait(Job<()>),
    Read(Job<Checked>),
}

/// What one check read.
struct Checked {
    /// Requests that were asked for by ID.
    found: Vec<(RequestId, Result<Row, PortError>)>,
    /// `None` when the list could not be read completely.
    list: Option<List>,
}

struct List {
    owner: bool,
    rows: Vec<Row>,
}

/// The request on the screen, or the one that comes back once the chat is idle.
struct Asking {
    row: Row,
    draft: Draft,
    stage: Stage,
    note: Option<Note>,
    panel: Option<Rc<Panel>>,
    /// Wakes the chat when the time for the request is over.
    closing: Option<Job<()>>,
}

/// What an approval would give.
struct Draft {
    term: Term,
    role: Option<PermissionTier>,
    approvals: bool,
    permissions: Vec<AssistantCapability>,
}

enum Stage {
    Ask,
    Duration { from_rights: bool },
    Rights,
    Reviewing,
    Confirm(Reviewed),
}

/// The effect as the host described it, bound to its digest.
struct Reviewed {
    review: ContentDigest,
    before: Option<Approval>,
    after: Choice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    Changed,
    Denied,
    Unchecked,
    NothingChosen,
}

enum Act {
    Review { job: Job<ReviewEnd>, refuse: bool },
    Decide { job: Job<Option<Row>>, sent: Follow },
}

enum ReviewEnd {
    Ready(Reviewed),
    /// The request as it is now.
    Changed(Row),
    Gone,
    Denied,
    /// Nothing was decided and the request is still the same.
    Unchecked,
}

/// A sent decision whose end is not known yet.
#[derive(Clone)]
struct Follow {
    id: RequestId,
    name: String,
    /// Recorded for sure; only the effect is open.
    recorded: bool,
}

impl Follow {
    fn of(row: &Row) -> Self {
        Self {
            id: row.id.clone(),
            name: sanitize_inline(&row.subject.label),
            recorded: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Background work
// ---------------------------------------------------------------------------

/// One background task and its answer.
struct Job<T> {
    /// Set for work that may be dropped halfway.
    stop: Option<AbortHandle>,
    answer: oneshot::Receiver<T>,
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Some(stop) = &self.stop {
            stop.abort();
        }
    }
}

enum Polled<T> {
    Pending,
    Done(T),
    Lost,
}

impl<T: Send + 'static> Job<T> {
    /// A sent decision is never `stoppable`.
    fn spawn(
        waker: Option<FrameRequester>,
        stoppable: bool,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        let (done, answer) = oneshot::channel();
        // Wakes the loop also when the work ends without an answer.
        let wake = Wake(waker);
        let task = tokio::spawn(async move {
            let _wake = wake;
            let _ = done.send(work.await);
        });
        Self {
            stop: stoppable.then(|| task.abort_handle()),
            answer,
        }
    }

    fn poll(&mut self) -> Polled<T> {
        match self.answer.try_recv() {
            Ok(value) => Polled::Done(value),
            Err(oneshot::error::TryRecvError::Empty) => Polled::Pending,
            Err(oneshot::error::TryRecvError::Closed) => Polled::Lost,
        }
    }
}

struct Wake(Option<FrameRequester>);

impl Drop for Wake {
    fn drop(&mut self) {
        if let Some(waker) = &self.0 {
            waker.schedule_frame();
        }
    }
}

async fn call(source: &dyn AccessSource, command: Command) -> Result<Reply, PortError> {
    command.validate()?;
    let reply = tokio::time::timeout(CALL_TIMEOUT, source.call(command.clone()))
        .await
        .map_err(|_| PortError::Transport("device access timed out".into()))??;
    reply.validate_for(&command)?;
    Ok(reply)
}

async fn get(source: &dyn AccessSource, id: RequestId) -> Result<Row, PortError> {
    match call(source, Command::Get { id }).await? {
        Reply::Row { row, .. } => Ok(row),
        Reply::Page(_) | Reply::Reviewed { .. } => {
            Err(PortError::Protocol("unexpected device access reply".into()))
        }
    }
}

/// Reads the open requests and, by ID, those the prompt still waits for.
async fn read(source: Arc<dyn AccessSource>, wanted: Vec<RequestId>) -> Checked {
    let list = read_list(&*source).await.ok();
    let mut found = Vec::with_capacity(wanted.len());
    for id in wanted {
        let listed = list
            .as_ref()
            .and_then(|list| list.rows.iter().find(|row| row.id == id));
        let row = match listed {
            Some(row) => Ok(row.clone()),
            None => get(&*source, id.clone()).await,
        };
        found.push((id, row));
    }
    Checked { found, list }
}

/// The host lists unanswered requests first, so the first other row ends it.
async fn read_list(source: &dyn AccessSource) -> Result<List, PortError> {
    let mut rows: Vec<Row> = Vec::new();
    let mut after = None;
    let limit = u8::try_from(MAX_ROWS).unwrap_or(u8::MAX);
    for _ in 0..MAX_PAGES {
        let Reply::Page(page) = call(source, Command::List { after, limit }).await? else {
            return Err(PortError::Protocol("unexpected device access reply".into()));
        };
        if !page.owner {
            return Ok(List {
                owner: false,
                rows: Vec::new(),
            });
        }
        let mut done = false;
        for row in page.rows {
            if !matches!(row.state, State::Open | State::Applying) {
                done = true;
                break;
            }
            if rows.iter().all(|known| known.id != row.id) {
                rows.push(row);
            }
        }
        after = page.more;
        if done || after.is_none() {
            break;
        }
    }
    Ok(List { owner: true, rows })
}

/// Asks the host for the exact effect of a choice. Changes nothing.
async fn review(source: Arc<dyn AccessSource>, row: Row, choice: Choice) -> ReviewEnd {
    let ask = |choice: &Choice| Command::Review {
        id: row.id.clone(),
        revision: row.revision,
        choice: choice.clone(),
    };
    let mut asked = choice;
    let mut reply = call(&*source, ask(&asked)).await;
    // The request does not say whether the device already answers approval
    // questions. Outside a join an approval has to keep that unchanged.
    if row.kind != Kind::Join
        && matches!(reply, Err(PortError::Denied(_)))
        && let Choice::Approve(approval) = &mut asked
        && !approval.approvals
    {
        approval.approvals = true;
        reply = call(&*source, ask(&asked)).await;
    }
    match reply {
        Ok(Reply::Reviewed {
            row: shown,
            review,
            before,
            after,
        }) => {
            if shown != row {
                ReviewEnd::Changed(shown)
            } else if within(&asked, &after) {
                ReviewEnd::Ready(Reviewed {
                    review,
                    before,
                    after,
                })
            } else {
                ReviewEnd::Unchecked
            }
        }
        Err(PortError::Denied(_)) => ReviewEnd::Denied,
        Err(PortError::Busy(_) | PortError::NotFound) => {
            match get(&*source, row.id.clone()).await {
                Ok(now) if now == row => ReviewEnd::Unchecked,
                Ok(now) => ReviewEnd::Changed(now),
                Err(PortError::NotFound) => ReviewEnd::Gone,
                Err(_) => ReviewEnd::Unchecked,
            }
        }
        Ok(_) | Err(_) => ReviewEnd::Unchecked,
    }
}

/// Whether the host's version gives no more than what was chosen.
fn within(asked: &Choice, after: &Choice) -> bool {
    match (asked, after) {
        (Choice::Refuse, Choice::Refuse) => true,
        (Choice::Approve(asked), Choice::Approve(after)) => {
            let assistant = match (&asked.assistant, &after.assistant) {
                (_, None) => true,
                (None, Some(_)) => false,
                (Some(asked), Some(after)) => {
                    asked.instance == after.instance
                        && after
                            .permissions
                            .iter()
                            .all(|permission| asked.permissions.contains(permission))
                }
            };
            asked.term == after.term
                && asked.role == after.role
                && asked.approvals == after.approvals
                && assistant
        }
        (Choice::Refuse, Choice::Approve(_)) | (Choice::Approve(_), Choice::Refuse) => false,
    }
}

/// Sends the reviewed choice once. Whatever goes wrong, only the state of the
/// request is read afterwards. `None` means that even this failed.
async fn decide(source: Arc<dyn AccessSource>, row: Row, reviewed: Reviewed) -> Option<Row> {
    let sent = call(
        &*source,
        Command::Decide {
            id: row.id.clone(),
            revision: row.revision,
            choice: reviewed.after,
            review: reviewed.review,
        },
    )
    .await;
    if let Ok(Reply::Row { row, .. }) = sent {
        return Some(row);
    }
    get(&*source, row.id).await.ok()
}

fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
}

// ---------------------------------------------------------------------------
// What a request can be answered with
// ---------------------------------------------------------------------------

/// Only a device with the role Owner can hold these.
fn owner_only(permission: AssistantCapability) -> bool {
    matches!(
        permission,
        AssistantCapability::Configure
            | AssistantCapability::ManageLifecycle
            | AssistantCapability::DelegateTasks
            | AssistantCapability::ManageDevices
    )
}

impl Draft {
    /// The suggestion of the host, without what the device could not hold.
    fn suggested(row: &Row) -> Self {
        let role = match row.kind {
            Kind::Renewal | Kind::Access => None,
            Kind::Role | Kind::Join => row
                .requested_role
                .filter(|role| *role != PermissionTier::Owner),
        };
        let mut draft = Self {
            term: row.proposed,
            role,
            approvals: false,
            permissions: Vec::new(),
        };
        if draft.for_owner(row) {
            draft.term = Term::UntilRevoked;
        }
        draft.permissions = draft.grantable(row);
        draft
    }

    /// The role the device has after the approval.
    fn target(&self, row: &Row) -> Option<PermissionTier> {
        self.role.or(row.current_role)
    }

    fn for_owner(&self, row: &Row) -> bool {
        self.target(row) == Some(PermissionTier::Owner)
    }

    fn grantable(&self, row: &Row) -> Vec<AssistantCapability> {
        let owner = self.for_owner(row);
        requested(row)
            .iter()
            .copied()
            .filter(|permission| owner || !owner_only(*permission))
            .collect()
    }

    fn withheld(&self, row: &Row) -> Vec<AssistantCapability> {
        let grantable = self.grantable(row);
        requested(row)
            .iter()
            .copied()
            .filter(|permission| !grantable.contains(permission))
            .collect()
    }

    /// `None` when the choice is empty or cannot be approved at all.
    fn approval(&self, row: &Row) -> Option<Approval> {
        self.target(row)?;
        let assistant = row
            .assistant
            .as_ref()
            .filter(|_| !self.permissions.is_empty())
            .map(|assistant| AssistantAccess {
                instance: assistant.instance.clone(),
                name: assistant.name.clone(),
                permissions: self.permissions.clone(),
            });
        let approval = Approval {
            term: self.term,
            role: self.role,
            approvals: self.approvals,
            assistant,
        };
        approval.validate().is_ok().then_some(approval)
    }
}

fn requested(row: &Row) -> &[AssistantCapability] {
    row.assistant
        .as_ref()
        .map_or(&[], |assistant| assistant.permissions.as_slice())
}

fn chooses_role(row: &Row) -> bool {
    matches!(row.kind, Kind::Role | Kind::Join)
}

// ---------------------------------------------------------------------------
// The dialog
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Later,
    Approve,
    Durations,
    Rights,
    Refuse,
    Back,
    Term(Term),
    Role(PermissionTier),
    Permission(AssistantCapability),
    Approvals,
    Next,
    Confirm,
}

/// What an event in the open dialog asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Ignored,
    Redraw,
    Later,
    /// Esc: one step back, or later on the first question.
    Cancel,
    Pick(Pick),
}

/// One step on the screen. The prompt owns it, and the overlay shares it while
/// it is visible.
struct Panel {
    dialog: RefCell<ChoiceDialog>,
    /// One per option of the dialog, in the same order.
    picks: Vec<Pick>,
    /// The last step takes no character keys at all.
    confirm: bool,
    /// Since when the step is readable. Earlier keys do not count.
    shown: Cell<Option<Instant>>,
    drawn: Cell<bool>,
    /// The terminal is too small to show the step completely.
    small: Cell<bool>,
}

impl std::fmt::Debug for Panel {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("AccessRequest")
    }
}

impl Panel {
    fn new(dialog: ChoiceDialog, picks: Vec<Pick>, confirm: bool) -> Rc<Self> {
        Rc::new(Self {
            dialog: RefCell::new(dialog),
            picks,
            confirm,
            shown: Cell::new(None),
            drawn: Cell::new(false),
            small: Cell::new(false),
        })
    }

    fn input(&self, event: &TuiEvent, at: Instant) -> Input {
        let key = match event {
            TuiEvent::Key(key) => *key,
            TuiEvent::Mouse(mouse) => {
                return if self.dialog.borrow().scroll_wheel(mouse.kind) {
                    Input::Redraw
                } else {
                    Input::Ignored
                };
            }
            // Pasted text is no answer.
            TuiEvent::Paste(_) | TuiEvent::Resize(..) | TuiEvent::Draw => return Input::Ignored,
        };
        if key.kind != KeyEventKind::Press {
            return Input::Ignored;
        }
        let later = key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D'));
        let armed = self.shown.get().is_some_and(|shown| {
            approval_dialog_key_is_armed(key, at.saturating_duration_since(shown))
        });
        if !armed {
            // Without room for the text nothing can be chosen, only left.
            if self.small.get() && later {
                return Input::Later;
            }
            if self.small.get() && key.code == KeyCode::Esc {
                return Input::Cancel;
            }
            // Someone is still typing: the time to read starts again.
            if let Some(shown) = self.shown.get() {
                self.shown.set(Some(shown.max(at)));
            }
            return Input::Ignored;
        }
        if later {
            return Input::Later;
        }
        if matches!(key.code, KeyCode::Char(_))
            && (self.confirm
                || key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT))
        {
            return Input::Ignored;
        }
        match self.dialog.borrow_mut().handle_key(key) {
            ChoiceAction::Stay => Input::Redraw,
            ChoiceAction::Cancel => Input::Cancel,
            ChoiceAction::Chosen(index) => self
                .picks
                .get(index)
                .copied()
                .map_or(Input::Ignored, Input::Pick),
        }
    }
}

impl OverlayView for Rc<Panel> {
    fn render(&self, area: Rect, buf: &mut Buffer, theme: style::Theme) {
        self.dialog.borrow().render(area, buf, theme);
        let readable = area.width >= MIN_LAYOUT_WIDTH && area.height >= MIN_LAYOUT_HEIGHT;
        self.drawn.set(readable);
        self.small.set(!readable);
    }

    /// The loop takes the keys before any shared routing.
    fn on_key(&mut self, _: KeyEvent) -> OverlayOutcome {
        OverlayOutcome::Stay
    }
}

impl Asking {
    fn new(row: Row, note: Option<Note>) -> Self {
        Self {
            draft: Draft::suggested(&row),
            row,
            stage: Stage::Ask,
            note,
            panel: None,
            closing: None,
        }
    }

    /// Back to the first question with the suggestion of the host.
    fn restart(&mut self) {
        self.draft = Draft::suggested(&self.row);
        self.stage = Stage::Ask;
    }

    /// The options of the current step. The first one never changes anything.
    fn options(&self, language: UiLanguage) -> Vec<(Pick, String)> {
        let row = &self.row;
        let own = |pick, key, english| (pick, tr_for(language, key, english).to_owned());
        let back = own(Pick::Back, "device_access.option_back", "Back");
        match &self.stage {
            Stage::Ask => {
                let mut options = vec![own(Pick::Later, "device_access.option_later", "Later")];
                if self.draft.approval(row).is_some() {
                    options.push((
                        Pick::Approve,
                        tr_args_for(
                            language,
                            "device_access.option_approve",
                            "Approve: {duration}",
                            &[("duration", &term_text(language, self.draft.term))],
                        ),
                    ));
                    if !self.draft.for_owner(row) {
                        options.push(own(
                            Pick::Durations,
                            "device_access.option_duration",
                            "Choose another duration",
                        ));
                    }
                }
                if self.can_change() {
                    options.push(own(
                        Pick::Rights,
                        "device_access.option_change",
                        "Change role or permissions",
                    ));
                }
                options.push(own(Pick::Refuse, "device_access.option_refuse", "Refuse"));
                options
            }
            Stage::Duration { .. } => {
                let suggested = Some(row.proposed).filter(|term| !TERMS.contains(term));
                let terms = suggested.into_iter().chain(TERMS);
                std::iter::once(back)
                    .chain(terms.map(|term| (Pick::Term(term), term_text(language, term))))
                    .collect()
            }
            Stage::Rights => {
                let mut options = vec![back];
                if chooses_role(row) {
                    options.extend(ROLES.map(|role| {
                        let mark = if self.draft.role == Some(role) {
                            "(x)"
                        } else {
                            "( )"
                        };
                        let role_name = role_text(language, Some(role));
                        (Pick::Role(role), format!("{mark} {role_name}"))
                    }));
                }
                options.extend(self.draft.grantable(row).into_iter().map(|permission| {
                    let mark = toggle(self.draft.permissions.contains(&permission));
                    let name = permission_text(language, permission);
                    (Pick::Permission(permission), format!("{mark} {name}"))
                }));
                if row.kind == Kind::Join {
                    let mark = toggle(self.draft.approvals);
                    let name = tr_for(
                        language,
                        "device_access.may_approve",
                        "May answer approval questions",
                    );
                    options.push((Pick::Approvals, format!("{mark} {name}")));
                }
                options.push(own(
                    Pick::Next,
                    "device_access.option_next",
                    "Continue with this choice",
                ));
                options
            }
            Stage::Reviewing => vec![back],
            Stage::Confirm(reviewed) => {
                let action = match &reviewed.after {
                    Choice::Refuse => {
                        tr_for(language, "device_access.confirm_refuse", "Refuse now").to_owned()
                    }
                    Choice::Approve(approval) => tr_args_for(
                        language,
                        "device_access.confirm_approve",
                        "Approve now: {duration}",
                        &[("duration", &term_text(language, approval.term))],
                    ),
                };
                vec![back, (Pick::Confirm, action)]
            }
        }
    }

    fn can_change(&self) -> bool {
        // Without any role the host cannot approve this request.
        self.draft.target(&self.row).is_some()
            && (chooses_role(&self.row) || !self.draft.grantable(&self.row).is_empty())
    }

    fn question(&self, language: UiLanguage) -> &'static str {
        let (key, english) = match &self.stage {
            Stage::Ask => ("device_access.ask", "Allow this access?"),
            Stage::Duration { .. } => (
                "device_access.ask_duration",
                "How long should this access last?",
            ),
            Stage::Rights => ("device_access.ask_rights", "What may this device do?"),
            Stage::Reviewing => (
                "device_access.reviewing",
                "The server checks this choice. Nothing is decided yet.",
            ),
            Stage::Confirm(_) => (
                "device_access.ask_confirm",
                "Please check once more. Nothing is decided yet.",
            ),
        };
        tr_for(language, key, english)
    }

    fn details(&self, language: UiLanguage) -> Vec<String> {
        let row = &self.row;
        let mut lines: Vec<String> = self
            .note
            .map(|note| note_text(language, note).to_owned())
            .into_iter()
            .collect();
        match &self.stage {
            Stage::Ask => {
                lines.push(kind_text(language, row.kind).to_owned());
                lines.extend(device_lines(language, row));
                lines.push(field(
                    language,
                    "device_access.current_role",
                    "Current role: {value}",
                    role_text(language, row.current_role),
                ));
                if let Some(role) = row.requested_role {
                    lines.push(field(
                        language,
                        "device_access.requested_role",
                        "Requested role: {value}",
                        role_text(language, Some(role)),
                    ));
                }
                if let Some(assistant) = &row.assistant {
                    lines.push(assistant_line(language, assistant));
                    lines.push(
                        tr_for(
                            language,
                            "device_access.requested_permissions",
                            "Requested permissions:",
                        )
                        .to_owned(),
                    );
                    lines.extend(permission_lines(language, &assistant.permissions));
                }
                lines.extend(self.withheld_line(language));
                lines.push(field(
                    language,
                    "device_access.current_end",
                    "Current end: {value}",
                    &end_text(language, row.current_end),
                ));
                if self.draft.approval(row).is_some() {
                    lines.push(field(
                        language,
                        "device_access.suggested_duration",
                        "Suggested duration: {value}",
                        &term_text(language, self.draft.term),
                    ));
                } else {
                    lines.push(
                        tr_for(
                            language,
                            "device_access.only_refuse",
                            "This request cannot be approved as it is.",
                        )
                        .to_owned(),
                    );
                }
                lines.extend(membership_line(language, row));
            }
            Stage::Duration { .. } | Stage::Reviewing => {
                lines.extend(device_lines(language, row));
            }
            Stage::Rights => {
                lines.extend(device_lines(language, row));
                lines.extend(
                    row.assistant
                        .as_ref()
                        .map(|assistant| assistant_line(language, assistant)),
                );
                lines.extend(self.withheld_line(language));
            }
            Stage::Confirm(reviewed) => {
                lines.extend(device_lines(language, row));
                lines.push(tr_for(language, "device_access.before", "Now:").to_owned());
                match &reviewed.before {
                    Some(before) => lines.extend(approval_lines(language, row, before)),
                    None => {
                        lines.push(format!(
                            "  {}",
                            tr_for(
                                language,
                                "device_access.before_unshown",
                                "The present access cannot be shown as an approval.",
                            )
                        ));
                        lines.push(format!(
                            "  {}",
                            field(
                                language,
                                "device_access.current_role",
                                "Current role: {value}",
                                role_text(language, row.current_role),
                            )
                        ));
                        lines.push(format!(
                            "  {}",
                            field(
                                language,
                                "device_access.current_end",
                                "Current end: {value}",
                                &end_text(language, row.current_end),
                            )
                        ));
                    }
                }
                lines.push(tr_for(language, "device_access.after", "Afterwards:").to_owned());
                match &reviewed.after {
                    Choice::Refuse => lines.push(format!(
                        "  {}",
                        tr_for(
                            language,
                            "device_access.after_refuse",
                            "The request is refused. The present access stays as it is.",
                        )
                    )),
                    Choice::Approve(after) => {
                        lines.extend(approval_lines(language, row, after));
                        lines.extend(membership_line(language, row));
                    }
                }
            }
        }
        lines
    }

    fn withheld_line(&self, language: UiLanguage) -> Option<String> {
        let withheld = self.draft.withheld(&self.row);
        if withheld.is_empty() {
            return None;
        }
        let names: Vec<&str> = withheld
            .into_iter()
            .map(|permission| permission_text(language, permission))
            .collect();
        Some(field(
            language,
            "device_access.withheld",
            "Only for owner devices, therefore left out: {value}",
            &names.join(", "),
        ))
    }

    /// `current` and `total` count the requests of this row of questions.
    fn dialog(
        &self,
        language: UiLanguage,
        current: usize,
        total: usize,
    ) -> (ChoiceDialog, Vec<Pick>) {
        let title = if total > 1 {
            tr_args_for(
                language,
                "device_access.title_count",
                "Request for device access {current} of {total}",
                &[
                    ("current", &current.to_string()),
                    ("total", &total.to_string()),
                ],
            )
        } else {
            tr_for(language, "device_access.title", "Request for device access").to_owned()
        };
        let (picks, options): (Vec<_>, Vec<_>) = self.options(language).into_iter().unzip();
        let hint = match &self.stage {
            Stage::Ask => tr_for(
                language,
                "device_access.keys_ask",
                "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc later",
            ),
            Stage::Duration { .. } | Stage::Rights | Stage::Reviewing | Stage::Confirm(_) => {
                tr_for(
                    language,
                    "device_access.keys_step",
                    "↑↓ select · Enter choose · Ctrl+↑↓ scroll · Esc back",
                )
            }
        };
        let dialog = ChoiceDialog::new(title, Some(self.question(language).to_owned()), options)
            .with_details(self.details(language))
            .with_footer_hint(hint);
        (dialog, picks)
    }
}

// ---------------------------------------------------------------------------
// Words
// ---------------------------------------------------------------------------

fn toggle(on: bool) -> &'static str {
    if on { "[x]" } else { "[ ]" }
}

fn field(language: UiLanguage, key: &str, english: &'static str, value: &str) -> String {
    tr_args_for(language, key, english, &[("value", value)])
}

fn kind_text(language: UiLanguage, kind: Kind) -> &'static str {
    let (key, english) = match kind {
        Kind::Renewal => (
            "device_access.kind_renewal",
            "A device asks to keep its access to a personal assistant.",
        ),
        Kind::Access => (
            "device_access.kind_access",
            "A device asks for access to a personal assistant.",
        ),
        Kind::Role => ("device_access.kind_role", "A device asks for a role."),
        Kind::Join => (
            "device_access.kind_join",
            "A new device wants to use this server.",
        ),
    };
    tr_for(language, key, english)
}

fn note_text(language: UiLanguage, note: Note) -> &'static str {
    let (key, english) = match note {
        Note::Changed => (
            "device_access.note_changed",
            "The request changed. This is the new state; nothing was sent.",
        ),
        Note::Denied => (
            "device_access.note_denied",
            "The server does not allow this choice. Nothing was decided.",
        ),
        Note::Unchecked => (
            "device_access.note_unchecked",
            "The choice could not be checked right now. Nothing was decided.",
        ),
        Note::NothingChosen => (
            "device_access.note_nothing_chosen",
            "Choose at least one permission or a role.",
        ),
    };
    tr_for(language, key, english)
}

/// The ID and the key code are always shown in full, to compare them.
fn device_lines(language: UiLanguage, row: &Row) -> [String; 3] {
    let subject = &row.subject;
    [
        field(
            language,
            "device_access.device",
            "Device: {value}",
            &sanitize_inline(&subject.label),
        ),
        field(
            language,
            "device_access.device_id",
            "Device ID: {value}",
            &sanitize_inline(subject.device.as_str()),
        ),
        field(
            language,
            "device_access.key_code",
            "Key code: {value}",
            &sanitize_inline(&subject.key_code),
        ),
    ]
}

fn assistant_line(language: UiLanguage, assistant: &AssistantAccess) -> String {
    tr_args_for(
        language,
        "device_access.assistant",
        "Assistant: {name} ({id})",
        &[
            ("name", &sanitize_inline(&assistant.name)),
            ("id", &sanitize_inline(assistant.instance.as_str())),
        ],
    )
}

fn membership_line(language: UiLanguage, row: &Row) -> Option<String> {
    row.needs_membership.then(|| {
        tr_for(
            language,
            "device_access.membership",
            "An approval also counts this device as yours.",
        )
        .to_owned()
    })
}

fn permission_lines(language: UiLanguage, permissions: &[AssistantCapability]) -> Vec<String> {
    permissions
        .iter()
        .map(|permission| format!("  - {}", permission_text(language, *permission)))
        .collect()
}

fn approval_lines(language: UiLanguage, row: &Row, approval: &Approval) -> Vec<String> {
    let role = match approval.role {
        Some(role) => field(
            language,
            "device_access.role",
            "Role: {value}",
            role_text(language, Some(role)),
        ),
        None => field(
            language,
            "device_access.role_unchanged",
            "Role: {value} (unchanged)",
            role_text(language, row.current_role),
        ),
    };
    let mut lines = vec![format!("  {role}")];
    if let Some(assistant) = &approval.assistant {
        lines.push(format!("  {}", assistant_line(language, assistant)));
        lines.push(format!(
            "  {}",
            tr_for(language, "device_access.permissions", "Permissions:")
        ));
        lines.extend(
            permission_lines(language, &assistant.permissions)
                .into_iter()
                .map(|line| format!("  {line}")),
        );
    }
    let approvals = if approval.approvals {
        tr_for(
            language,
            "device_access.approvals_yes",
            "May answer approval questions: yes",
        )
    } else {
        tr_for(
            language,
            "device_access.approvals_no",
            "May answer approval questions: no",
        )
    };
    lines.push(format!("  {approvals}"));
    let duration = field(
        language,
        "device_access.duration",
        "Duration: {value}",
        &term_text(language, approval.term),
    );
    lines.push(format!("  {duration}"));
    lines
}

fn role_text(language: UiLanguage, role: Option<PermissionTier>) -> &'static str {
    let (key, english) = match role {
        None => ("device_access.role_none", "none"),
        Some(PermissionTier::Observer) => ("device_access.role_observer", "Observer (reads only)"),
        Some(PermissionTier::Operator) => ("device_access.role_operator", "Operator (normal use)"),
        Some(PermissionTier::Maintainer) => (
            "device_access.role_maintainer",
            "Maintainer (also changes settings)",
        ),
        Some(PermissionTier::Owner) => ("device_access.role_owner", "Owner (all rights)"),
    };
    tr_for(language, key, english)
}

fn permission_text(language: UiLanguage, permission: AssistantCapability) -> &'static str {
    let (key, english) = match permission {
        AssistantCapability::Discover => (
            "device_access.permission_discover",
            "See that the assistant exists",
        ),
        AssistantCapability::ReadConversation => (
            "device_access.permission_read_conversation",
            "Read the conversation",
        ),
        AssistantCapability::SendMessage => {
            ("device_access.permission_send_message", "Send messages")
        }
        AssistantCapability::Configure => (
            "device_access.permission_configure",
            "Change the assistant's settings",
        ),
        AssistantCapability::ObserveActivity => (
            "device_access.permission_observe_activity",
            "See what the assistant is doing",
        ),
        AssistantCapability::SteerTasks => {
            ("device_access.permission_steer_tasks", "Guide running work")
        }
        AssistantCapability::DelegateTasks => {
            ("device_access.permission_delegate_tasks", "Hand out work")
        }
        AssistantCapability::CancelTasks => {
            ("device_access.permission_cancel_tasks", "Stop running work")
        }
        AssistantCapability::ManageMemory => (
            "device_access.permission_manage_memory",
            "Manage what it remembers",
        ),
        AssistantCapability::ManageDevices => (
            "device_access.permission_manage_devices",
            "Manage the devices of the assistant",
        ),
        AssistantCapability::ManageTriggers => (
            "device_access.permission_manage_triggers",
            "Manage reminders and watches",
        ),
        AssistantCapability::ReadPersonaRevision => (
            "device_access.permission_read_persona_revision",
            "Read the assistant's personality",
        ),
        AssistantCapability::ManageLifecycle => (
            "device_access.permission_manage_lifecycle",
            "Pause and resume the assistant",
        ),
    };
    tr_for(language, key, english)
}

fn term_text(language: UiLanguage, term: Term) -> String {
    let secs = match term {
        Term::UntilRevoked => {
            return tr_for(language, "device_access.until_revoked", "until revoked").to_owned();
        }
        Term::Seconds(secs) => secs,
    };
    let count = |key: &str, english: &'static str, count: u32| {
        tr_args_for(language, key, english, &[("count", &count.to_string())])
    };
    match secs {
        DAY => tr_for(language, "device_access.term_day", "1 day").to_owned(),
        secs if secs == 365 * DAY => {
            tr_for(language, "device_access.term_year", "1 year").to_owned()
        }
        secs if secs % DAY == 0 => count("device_access.term_days", "{count} days", secs / DAY),
        3_600 => tr_for(language, "device_access.term_hour", "1 hour").to_owned(),
        secs if secs % 3_600 == 0 => {
            count("device_access.term_hours", "{count} hours", secs / 3_600)
        }
        secs => tr_args_for(
            language,
            "device_access.term_exact",
            "{days} d {hours} h {minutes} min {seconds} s",
            &[
                ("days", &(secs / DAY).to_string()),
                ("hours", &(secs % DAY / 3_600).to_string()),
                ("minutes", &(secs % 3_600 / 60).to_string()),
                ("seconds", &(secs % 60).to_string()),
            ],
        ),
    }
}

/// An unknown end is named so. It never looks like a date.
fn end_text(language: UiLanguage, end: Option<End>) -> String {
    let unix = match end {
        Some(End::UntilRevoked) => {
            return tr_for(language, "device_access.until_revoked", "until revoked").to_owned();
        }
        Some(End::At(unix)) => unix,
        None => return tr_for(language, "device_access.unknown", "not known").to_owned(),
    };
    let Ok(time) = jiff::Timestamp::from_second(unix) else {
        return tr_for(language, "device_access.unknown", "not known").to_owned();
    };
    let time = time
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string();
    if unix <= unix_now() {
        tr_args_for(
            language,
            "device_access.end_past",
            "{time} (ended)",
            &[("time", &time)],
        )
    } else {
        time
    }
}

/// One line about a decision whose state the host reported.
fn result_text(language: UiLanguage, name: &str, row: &Row) -> String {
    let (key, english) = match row.state {
        State::Open => (
            "device_access.result_open",
            "{name}: nothing has been decided yet. The request is asked again.",
        ),
        State::Applying => (
            "device_access.result_applying",
            "{name}: the approval is recorded. The server is putting it into effect.",
        ),
        State::Applied => (
            "device_access.result_applied",
            "{name}: the access is approved and in effect.",
        ),
        State::Refused => (
            "device_access.result_refused",
            "{name}: the request is refused.",
        ),
        State::Superseded => (
            "device_access.result_superseded",
            "{name}: the request was replaced by a newer change.",
        ),
        State::Lapsed => (
            "device_access.result_lapsed",
            "{name}: the time for this request is over.",
        ),
        State::Failed => {
            let failure = row
                .decision
                .as_ref()
                .and_then(|decision| decision.failure)
                .unwrap_or(FailureCode::Internal);
            match failure {
                FailureCode::SubjectChanged => (
                    "device_access.failed_subject_changed",
                    "{name}: the approval did not take effect, because the device or its rights changed.",
                ),
                FailureCode::Revoked => (
                    "device_access.failed_revoked",
                    "{name}: the approval did not take effect, because the device was removed.",
                ),
                FailureCode::RestartRequired => (
                    "device_access.failed_restart_required",
                    "{name}: the approval takes effect only after a restart of the server.",
                ),
                FailureCode::Storage => (
                    "device_access.failed_storage",
                    "{name}: the approval did not take effect, because the server could not save it.",
                ),
                FailureCode::Internal => (
                    "device_access.failed_internal",
                    "{name}: the approval did not take effect, because of an error on the server.",
                ),
            }
        }
    };
    tr_args_for(language, key, english, &[("name", name)])
}

fn say(app: &mut ChatApp, key: &str, english: &'static str, name: &str) {
    let text = tr_args_for(app.language, key, english, &[("name", name)]);
    app.push_line(Role::System, text);
}

fn say_unknown(app: &mut ChatApp, name: &str) {
    say(
        app,
        "device_access.result_unknown",
        "{name}: it is not known whether the decision arrived. It is not sent again; the state is read again soon.",
        name,
    );
}

fn say_lapsed(app: &mut ChatApp, name: &str) {
    say(
        app,
        "device_access.result_lapsed",
        "{name}: the time for this request is over.",
        name,
    );
}

fn say_elsewhere(app: &mut ChatApp, name: &str) {
    say(
        app,
        "device_access.elsewhere",
        "{name}: this request was already answered or closed elsewhere.",
        name,
    );
}

// ---------------------------------------------------------------------------
// The prompt
// ---------------------------------------------------------------------------

impl AccessPrompt {
    /// Without a source the prompt never asks anything.
    pub(crate) fn new(source: Option<Arc<dyn AccessSource>>) -> Self {
        Self {
            source,
            ..Self::default()
        }
    }

    pub(super) fn set_waker(&mut self, waker: FrameRequester) {
        self.waker = Some(waker);
    }

    /// Another server or another way to it. Nothing read or put off so far
    /// applies there. The same source changes nothing.
    pub(super) fn mount(&mut self, app: &mut ChatApp, source: Option<Arc<dyn AccessSource>>) {
        let same = match (&self.source, &source) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        };
        if same {
            return;
        }
        self.step_aside(app);
        if let Some(Act::Decide { sent, .. }) = &self.act {
            say_unread(app, &sent.name);
        }
        for sent in self.follow.iter().filter(|sent| !sent.recorded) {
            say_unread(app, &sent.name);
        }
        *self = Self {
            source,
            waker: self.waker.take(),
            ..Self::default()
        };
    }

    /// Only the overlay holds a second reference to the dialog.
    pub(super) fn is_open(&self) -> bool {
        self.asking
            .as_ref()
            .and_then(|asking| asking.panel.as_ref())
            .is_some_and(|panel| Rc::strong_count(panel) > 1)
    }

    /// Takes in finished work, starts what is due and, while the chat is
    /// `idle`, shows the next question. True asks for a new frame.
    pub(super) fn poll(&mut self, app: &mut ChatApp, idle: bool) -> bool {
        if self.source.is_none() {
            return false;
        }
        let mut redraw = self.settle_act(app);
        redraw |= self.settle_check(app);
        self.start_check();
        if idle {
            redraw |= self.show(app);
        } else {
            redraw |= self.step_aside(app);
        }
        redraw
    }

    /// Something more important needs the screen. The request comes back at
    /// its first question; a decision already sent is not lost.
    pub(crate) fn step_aside(&mut self, app: &mut ChatApp) -> bool {
        let visible = self.is_open();
        self.close(app);
        if matches!(self.act, Some(Act::Review { .. })) {
            self.act = None;
        }
        if let Some(asking) = &mut self.asking {
            asking.restart();
        }
        visible
    }

    /// Takes every event while the dialog is open, `None` otherwise.
    pub(super) fn event(
        &mut self,
        app: &mut ChatApp,
        event: &TuiEvent,
        captured_at: Option<Instant>,
    ) -> Option<bool> {
        if !self.is_open() || matches!(event, TuiEvent::Draw | TuiEvent::Resize(..)) {
            return None;
        }
        let input = self
            .asking
            .as_ref()?
            .panel
            .as_ref()?
            .input(event, captured_at.unwrap_or_else(Instant::now));
        match input {
            Input::Ignored => return Some(false),
            Input::Redraw => return Some(true),
            Input::Later => self.put_off(app),
            Input::Cancel => self.back(app),
            Input::Pick(pick) => self.pick(app, pick),
        }
        self.show(app);
        Some(true)
    }

    /// After every completed frame.
    pub(super) fn did_draw(&self) {
        let visible = self.is_open();
        if let Some(panel) = self
            .asking
            .as_ref()
            .and_then(|asking| asking.panel.as_ref())
        {
            let shown = (panel.drawn.replace(false) && visible)
                .then(|| panel.shown.get().unwrap_or_else(Instant::now));
            panel.shown.set(shown);
        }
    }

    /// The text moved: it has to be readable again first.
    pub(super) fn resized(&self) {
        if let Some(panel) = self
            .asking
            .as_ref()
            .and_then(|asking| asking.panel.as_ref())
        {
            panel.shown.set(None);
        }
    }

    // -- Checks -------------------------------------------------------------

    fn start_check(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        // A decision under way reads the state itself.
        if self.check.is_some() || matches!(self.act, Some(Act::Decide { .. })) {
            return;
        }
        let waker = self.waker.clone();
        self.check = Some(if self.checked {
            Check::Wait(Job::spawn(waker, true, tokio::time::sleep(CHECK_INTERVAL)))
        } else {
            let mut wanted: Vec<RequestId> =
                self.follow.iter().map(|sent| sent.id.clone()).collect();
            wanted.extend(self.asking.as_ref().map(|asking| asking.row.id.clone()));
            Check::Read(Job::spawn(waker, true, read(Arc::clone(source), wanted)))
        });
    }

    fn settle_check(&mut self, app: &mut ChatApp) -> bool {
        let checked = match &mut self.check {
            None => return false,
            Some(Check::Wait(job)) => match job.poll() {
                Polled::Pending => return false,
                Polled::Done(()) | Polled::Lost => {
                    self.check = None;
                    self.checked = false;
                    return false;
                }
            },
            Some(Check::Read(job)) => match job.poll() {
                Polled::Pending => return false,
                Polled::Done(checked) => Some(checked),
                Polled::Lost => None,
            },
        };
        self.check = None;
        self.checked = true;
        checked.is_some_and(|checked| self.apply(app, checked))
    }

    fn apply(&mut self, app: &mut ChatApp, checked: Checked) -> bool {
        let mut redraw = false;
        for sent in std::mem::take(&mut self.follow) {
            let Some((_, found)) = checked.found.iter().find(|(id, _)| *id == sent.id) else {
                self.follow.push(sent);
                continue;
            };
            match found {
                Ok(row) if row.state == State::Applying && sent.recorded => self.follow.push(sent),
                Ok(row) => {
                    self.report(app, sent, row);
                    redraw = true;
                }
                Err(PortError::NotFound) => {
                    say_unread(app, &sent.name);
                    redraw = true;
                }
                Err(_) => self.follow.push(sent),
            }
        }
        let Some(list) = checked.list else {
            return redraw;
        };
        self.rows = list
            .rows
            .into_iter()
            .filter(|row| {
                row.state == State::Open && self.follow.iter().all(|sent| sent.id != row.id)
            })
            .collect();
        let Some(asking) = &self.asking else {
            return redraw;
        };
        let name = sanitize_inline(&asking.row.subject.label);
        if !list.owner {
            self.drop_question(app);
            say(
                app,
                "device_access.not_owner",
                "{name}: this connection may no longer decide requests.",
                &name,
            );
            return true;
        }
        let id = &asking.row.id;
        let now = match self.rows.iter().find(|row| row.id == *id) {
            Some(row) => row.clone(),
            None => match checked.found.into_iter().find(|(found, _)| found == id) {
                Some((_, Ok(row))) => row,
                Some((_, Err(PortError::NotFound))) => {
                    self.drop_question(app);
                    say_elsewhere(app, &name);
                    return true;
                }
                // Nothing is known about it: the question stays.
                Some((_, Err(_))) | None => return redraw,
            },
        };
        if now == asking.row {
            return redraw;
        }
        self.replaced(app, now);
        true
    }

    /// The request on the screen is no longer the one that was shown.
    fn replaced(&mut self, app: &mut ChatApp, now: Row) {
        let name = sanitize_inline(&now.subject.label);
        self.close(app);
        if matches!(self.act, Some(Act::Review { .. })) {
            self.act = None;
        }
        self.rows.retain(|row| row.id != now.id);
        match now.state {
            State::Open => {
                self.rows.insert(0, now.clone());
                self.asking = Some(Asking::new(now, Some(Note::Changed)));
            }
            State::Lapsed => {
                self.drop_question(app);
                say_lapsed(app, &name);
            }
            State::Applying
            | State::Applied
            | State::Refused
            | State::Superseded
            | State::Failed => {
                self.drop_question(app);
                if self.sent.contains(&now.id) {
                    self.report(app, Follow::of(&now), &now);
                } else {
                    say_elsewhere(app, &name);
                }
            }
        }
    }

    // -- Questions ----------------------------------------------------------

    fn waiting(&self) -> impl Iterator<Item = &Row> {
        let now = unix_now();
        self.rows.iter().filter(move |row| {
            row.closes_unix > now && !self.later.contains(&(row.id.clone(), row.revision))
        })
    }

    /// Which request of how many the current question is about.
    fn position(&self) -> (usize, usize) {
        let asked = self.asking.as_ref().map(|asking| &asking.row.id);
        let others = self.waiting().filter(|row| Some(&row.id) != asked).count();
        (self.answered + 1, self.answered + 1 + others)
    }

    /// Puts the current question on the screen, or the next one. A question
    /// whose time is over leaves the screen.
    fn show(&mut self, app: &mut ChatApp) -> bool {
        let mut redraw = false;
        if let Some(asking) = &self.asking
            && asking.row.closes_unix <= unix_now()
        {
            let name = sanitize_inline(&asking.row.subject.label);
            self.drop_question(app);
            say_lapsed(app, &name);
            redraw = true;
        }
        if self.is_open()
            || app.session_ui.overlay.is_some()
            || matches!(self.act, Some(Act::Decide { .. }))
        {
            return redraw;
        }
        if self.asking.is_none() {
            let next = self.waiting().next().cloned();
            self.asking = next.map(|row| Asking::new(row, None));
        }
        let (current, total) = self.position();
        let Some(asking) = &mut self.asking else {
            self.answered = 0;
            return redraw;
        };
        let (dialog, picks) = asking.dialog(app.language, current, total);
        let panel = Panel::new(dialog, picks, matches!(asking.stage, Stage::Confirm(_)));
        asking.panel = Some(Rc::clone(&panel));
        if asking.closing.is_none() {
            let left = asking.row.closes_unix.saturating_sub(unix_now());
            let left = Duration::from_secs(u64::try_from(left).unwrap_or(0));
            asking.closing = Some(Job::spawn(
                self.waker.clone(),
                true,
                tokio::time::sleep(left),
            ));
        }
        app.open_overlay_view(Box::new(panel));
        app.viewport.full_redraw.set(true);
        true
    }

    /// Takes the dialog off the screen. The question itself stays.
    fn close(&mut self, app: &mut ChatApp) {
        let visible = self.is_open();
        if let Some(asking) = &mut self.asking {
            asking.panel = None;
        }
        if visible {
            app.session_ui.overlay = None;
            app.viewport.full_redraw.set(true);
        }
    }

    /// The request is no question any more.
    fn drop_question(&mut self, app: &mut ChatApp) {
        self.close(app);
        if matches!(self.act, Some(Act::Review { .. })) {
            self.act = None;
        }
        if let Some(asking) = self.asking.take() {
            self.rows.retain(|row| row.id != asking.row.id);
            self.answered += 1;
        }
    }

    fn put_off(&mut self, app: &mut ChatApp) {
        if let Some(asking) = &self.asking {
            self.later
                .insert((asking.row.id.clone(), asking.row.revision));
        }
        self.drop_question(app);
    }

    fn back(&mut self, app: &mut ChatApp) {
        let Some(asking) = &mut self.asking else {
            return;
        };
        match asking.stage {
            Stage::Ask => return self.put_off(app),
            Stage::Duration { from_rights: true } => asking.stage = Stage::Rights,
            Stage::Duration { from_rights: false }
            | Stage::Rights
            | Stage::Reviewing
            | Stage::Confirm(_) => asking.restart(),
        }
        asking.note = None;
        if matches!(self.act, Some(Act::Review { .. })) {
            self.act = None;
        }
        self.close(app);
    }

    fn pick(&mut self, app: &mut ChatApp, pick: Pick) {
        let Some(asking) = &mut self.asking else {
            return;
        };
        match pick {
            Pick::Later => return self.put_off(app),
            Pick::Back => return self.back(app),
            Pick::Refuse => return self.start_review(app, Choice::Refuse),
            Pick::Confirm => return self.start_decision(app),
            Pick::Approve => return self.review_draft(app),
            Pick::Term(term) => {
                asking.draft.term = term;
                return self.review_draft(app);
            }
            Pick::Durations => asking.stage = Stage::Duration { from_rights: false },
            Pick::Rights => asking.stage = Stage::Rights,
            Pick::Next => {
                if asking.draft.approval(&asking.row).is_none() {
                    asking.note = Some(Note::NothingChosen);
                    return self.refresh(app);
                }
                if asking.draft.for_owner(&asking.row) {
                    return self.review_draft(app);
                }
                asking.stage = Stage::Duration { from_rights: true };
            }
            Pick::Role(role) => {
                asking.draft.role = Some(role);
                return self.refresh(app);
            }
            Pick::Permission(permission) => {
                let draft = &mut asking.draft;
                let wanted = !draft.permissions.contains(&permission);
                // The order of the request is the order the host expects.
                draft.permissions = requested(&asking.row)
                    .iter()
                    .copied()
                    .filter(|known| {
                        if *known == permission {
                            wanted
                        } else {
                            draft.permissions.contains(known)
                        }
                    })
                    .collect();
                return self.refresh(app);
            }
            Pick::Approvals => {
                asking.draft.approvals = !asking.draft.approvals;
                return self.refresh(app);
            }
        }
        asking.note = None;
        self.close(app);
    }

    /// Shows the new marks in the same step: selection, scroll position and
    /// the time it has been readable stay.
    fn refresh(&mut self, app: &mut ChatApp) {
        let Some(asking) = &self.asking else {
            return;
        };
        let (current, total) = self.position();
        let (dialog, picks) = asking.dialog(app.language, current, total);
        match &asking.panel {
            Some(panel) if panel.picks == picks => {
                panel.dialog.borrow_mut().refresh_owned_presentation(dialog);
            }
            Some(_) | None => self.close(app),
        }
    }

    // -- Review and decision ------------------------------------------------

    fn review_draft(&mut self, app: &mut ChatApp) {
        let approval = self
            .asking
            .as_ref()
            .and_then(|asking| asking.draft.approval(&asking.row));
        if let Some(approval) = approval {
            self.start_review(app, Choice::Approve(approval));
        }
    }

    fn start_review(&mut self, app: &mut ChatApp, choice: Choice) {
        let (Some(asking), Some(source)) = (&mut self.asking, &self.source) else {
            return;
        };
        asking.stage = Stage::Reviewing;
        asking.note = None;
        let refuse = choice == Choice::Refuse;
        let work = review(Arc::clone(source), asking.row.clone(), choice);
        self.act = Some(Act::Review {
            job: Job::spawn(self.waker.clone(), true, work),
            refuse,
        });
        self.close(app);
    }

    /// The only place that sends a decision, and only what was just confirmed.
    fn start_decision(&mut self, app: &mut ChatApp) {
        if !matches!(
            self.asking.as_ref().map(|asking| &asking.stage),
            Some(Stage::Confirm(_))
        ) {
            return;
        }
        let Some(source) = self.source.clone() else {
            return;
        };
        self.close(app);
        let Some(asking) = self.asking.take() else {
            return;
        };
        let Stage::Confirm(reviewed) = asking.stage else {
            return;
        };
        let row = asking.row;
        self.rows.retain(|other| other.id != row.id);
        self.answered += 1;
        let sent = Follow::of(&row);
        if row.closes_unix <= unix_now() {
            say_lapsed(app, &sent.name);
            return;
        }
        // An older answer about this request must not be mixed with the result.
        self.check = None;
        self.sent.insert(row.id.clone());
        let work = decide(source, row, reviewed);
        self.act = Some(Act::Decide {
            job: Job::spawn(self.waker.clone(), false, work),
            sent,
        });
    }

    fn settle_act(&mut self, app: &mut ChatApp) -> bool {
        match self.act.take() {
            None => false,
            Some(Act::Review { mut job, refuse }) => {
                let end = match job.poll() {
                    Polled::Pending => {
                        self.act = Some(Act::Review { job, refuse });
                        return false;
                    }
                    Polled::Done(end) => end,
                    Polled::Lost => ReviewEnd::Unchecked,
                };
                self.reviewed(app, end, refuse);
                true
            }
            Some(Act::Decide { mut job, sent }) => {
                let row = match job.poll() {
                    Polled::Pending => {
                        self.act = Some(Act::Decide { job, sent });
                        return false;
                    }
                    Polled::Done(row) => row,
                    Polled::Lost => None,
                };
                self.checked = false;
                match row {
                    Some(row) => {
                        if row.state == State::Open {
                            // Asked again from the start, not as another one.
                            self.answered = self.answered.saturating_sub(1);
                            self.rows.insert(0, row.clone());
                        }
                        self.report(app, sent, &row);
                    }
                    None => {
                        say_unknown(app, &sent.name);
                        self.follow.push(sent);
                    }
                }
                true
            }
        }
    }

    fn reviewed(&mut self, app: &mut ChatApp, end: ReviewEnd, refuse: bool) {
        self.close(app);
        let Some(asking) = &mut self.asking else {
            return;
        };
        match end {
            ReviewEnd::Ready(reviewed) => asking.stage = Stage::Confirm(reviewed),
            ReviewEnd::Changed(row) => self.replaced(app, row),
            ReviewEnd::Gone => {
                let name = sanitize_inline(&asking.row.subject.label);
                self.drop_question(app);
                say_elsewhere(app, &name);
            }
            ReviewEnd::Denied => {
                asking.note = Some(Note::Denied);
                if !refuse && asking.can_change() {
                    asking.stage = Stage::Rights;
                } else {
                    asking.restart();
                }
            }
            ReviewEnd::Unchecked => {
                asking.note = Some(Note::Unchecked);
                asking.restart();
            }
        }
    }

    /// One line about a sent decision. An unfinished one is read again.
    fn report(&mut self, app: &mut ChatApp, sent: Follow, row: &Row) {
        let text = result_text(app.language, &sent.name, row);
        app.push_line(Role::System, text);
        if row.state == State::Applying {
            self.follow.push(Follow {
                recorded: true,
                ..sent
            });
        }
    }
}

/// The state of a sent decision can no longer be read from here.
fn say_unread(app: &mut ChatApp, name: &str) {
    say(
        app,
        "device_access.result_unread",
        "{name}: it is not known whether the decision took effect. It is not sent again. Look at the list of devices.",
        name,
    );
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{MutexGuard, PoisonError};

    use harw_protocol::device_access::{DecidedBy, Decision, Page, Subject};
    use harw_protocol::uia::AssistantInstanceId;
    use harw_types::{DeviceId, NodeId};

    use super::super::tests::test_chat_app;
    use super::*;
    use crate::overlay_view::buffer_text;
    use crate::test_support::{TestError, TestResult, ctx, missing};

    /// How the fake host treats a decision.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Answer {
        Record,
        /// Recorded, but the reply is lost.
        LoseReply,
        /// Neither recorded nor readable for now.
        Silent,
    }

    struct Desk {
        owner: bool,
        /// The device may already answer approval questions.
        approvals: bool,
        rows: Vec<Row>,
        answer: Answer,
        failing: bool,
        commands: Vec<Command>,
    }

    struct Host(Mutex<Desk>);

    impl Host {
        fn new(rows: Vec<Row>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(Desk {
                owner: true,
                approvals: false,
                rows,
                answer: Answer::Record,
                failing: false,
                commands: Vec::new(),
            })))
        }

        fn desk(&self) -> MutexGuard<'_, Desk> {
            self.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn sent(&self, matches: impl Fn(&Command) -> bool) -> usize {
            self.desk()
                .commands
                .iter()
                .filter(|command| matches(command))
                .count()
        }

        fn decisions(&self) -> usize {
            self.sent(|command| matches!(command, Command::Decide { .. }))
        }

        fn reviews(&self) -> usize {
            self.sent(|command| matches!(command, Command::Review { .. }))
        }
    }

    impl Desk {
        fn row(&mut self, id: &RequestId) -> Result<&mut Row, PortError> {
            self.rows
                .iter_mut()
                .find(|row| row.id == *id)
                .ok_or(PortError::NotFound)
        }

        fn answer(&mut self, command: Command) -> Result<Reply, PortError> {
            self.commands.push(command.clone());
            if self.failing {
                return Err(PortError::Transport("offline".into()));
            }
            match command {
                Command::List { .. } => Ok(Reply::Page(Page {
                    revision: 1,
                    owner: self.owner,
                    defaults: Vec::new(),
                    own_role: PermissionTier::Owner,
                    own_role_end: End::UntilRevoked,
                    own_assistants: Vec::new(),
                    rows: self.rows.clone(),
                    more: None,
                })),
                Command::Get { id } => Ok(Reply::Row {
                    row: self.row(&id)?.clone(),
                    profile: None,
                }),
                Command::Review {
                    id,
                    revision,
                    choice,
                } => {
                    let approvals = self.approvals;
                    let row = self.row(&id)?.clone();
                    if row.revision != revision {
                        return Err(PortError::Busy("changed".into()));
                    }
                    if row.kind != Kind::Join
                        && let Choice::Approve(approval) = &choice
                        && approval.approvals != approvals
                    {
                        return Err(PortError::Denied("inadmissible".into()));
                    }
                    Ok(Reply::Reviewed {
                        row,
                        review: ContentDigest::of(b"review"),
                        before: None,
                        after: choice,
                    })
                }
                Command::Decide { id, choice, .. } => {
                    let answer = self.answer;
                    if answer == Answer::Silent {
                        self.failing = true;
                        return Err(PortError::Transport("lost".into()));
                    }
                    let row = self.row(&id)?;
                    let refused = choice == Choice::Refuse;
                    row.state = if refused {
                        State::Refused
                    } else {
                        State::Applying
                    };
                    row.decision = Some(Decision {
                        choice,
                        by: DecidedBy::Local,
                        at_unix: 2,
                        end: (!refused).then_some(End::UntilRevoked),
                        failure: None,
                    });
                    if answer == Answer::LoseReply {
                        return Err(PortError::Transport("lost".into()));
                    }
                    Ok(Reply::Row {
                        row: row.clone(),
                        profile: None,
                    })
                }
                Command::Ask(_) | Command::Propose(_) | Command::SetDefault { .. } => {
                    Err(PortError::Denied("not for the prompt".into()))
                }
            }
        }
    }

    impl AccessSource for Host {
        fn call(&self, command: Command) -> PortFuture<'_, Reply> {
            let reply = self.desk().answer(command);
            Box::pin(async move { reply })
        }
    }

    fn row(digit: char, kind: Kind) -> TestResult<Row> {
        let assistant = matches!(kind, Kind::Renewal | Kind::Access)
            .then(|| {
                Ok::<_, TestError>(AssistantAccess {
                    instance: AssistantInstanceId::parse("uia-1").map_err(ctx("instance"))?,
                    name: "Ada".into(),
                    permissions: vec![
                        AssistantCapability::ReadConversation,
                        AssistantCapability::SendMessage,
                    ],
                })
            })
            .transpose()?;
        let role = matches!(kind, Kind::Role | Kind::Join).then_some(PermissionTier::Operator);
        Ok(Row {
            id: RequestId::parse(&digit.to_string().repeat(32)).map_err(ctx("request id"))?,
            revision: NonZeroU64::MIN,
            kind,
            state: State::Open,
            subject: Subject {
                device: DeviceId::try_from_str(format!("phone-{digit}")).map_err(ctx("device"))?,
                node: NodeId::try_from_str("node-a").map_err(ctx("node"))?,
                label: format!("Phone {digit}"),
                key_code: format!("blake3:{}", "0f".repeat(8)),
            },
            current_role: (kind != Kind::Join).then_some(PermissionTier::Observer),
            requested_role: role,
            assistant,
            current_end: None,
            proposed: Term::Seconds(30 * DAY),
            needs_membership: false,
            created_unix: 1,
            closes_unix: unix_now() + 600,
            decision: None,
        })
    }

    /// A server with one open request.
    pub(in crate::app) fn one_request(owner: bool) -> TestResult<Arc<dyn AccessSource>> {
        let host = Host::new(vec![row('a', Kind::Renewal)?]);
        host.desk().owner = owner;
        Ok(host)
    }

    /// One prompt over a fake host.
    struct Rig {
        app: ChatApp,
        host: Arc<Host>,
        prompt: AccessPrompt,
    }

    impl Rig {
        fn new(rows: Vec<Row>) -> TestResult<Self> {
            let host = Host::new(rows);
            Ok(Self {
                app: test_chat_app()?,
                prompt: AccessPrompt::new(Some(Arc::clone(&host) as Arc<dyn AccessSource>)),
                host,
            })
        }

        async fn turn(&mut self, idle: bool) {
            for _ in 0..12 {
                self.prompt.poll(&mut self.app, idle);
                tokio::task::yield_now().await;
            }
            self.prompt.poll(&mut self.app, idle);
        }

        /// As if the interval had passed.
        async fn next_check(&mut self) {
            self.prompt.check = None;
            self.prompt.checked = false;
            self.turn(true).await;
        }

        fn draw(&self) -> TestResult<String> {
            let Some(Overlay::View(view)) = &self.app.session_ui.overlay else {
                return Err(TestError::Missing("access question"));
            };
            let area = Rect::new(0, 0, 110, 40);
            let mut buf = Buffer::empty(area);
            view.render(area, &mut buf, style::Theme::Dark);
            self.prompt.did_draw();
            Ok(buffer_text(&buf))
        }

        fn key_after(&mut self, code: KeyCode, delay: Duration) -> Option<bool> {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            self.prompt.event(
                &mut self.app,
                &TuiEvent::Key(key),
                Some(Instant::now() + delay),
            )
        }

        async fn press(&mut self, code: KeyCode) -> TestResult {
            self.draw()?;
            self.key_after(code, APPROVAL_ARMING_DELAY + Duration::from_millis(50));
            self.turn(true).await;
            Ok(())
        }

        fn said(&self, text: &str) -> bool {
            self.app
                .session_ui
                .export_entries
                .iter()
                .any(|entry| matches!(entry, ExportEntry::System(line) if line.contains(text)))
        }
    }

    #[tokio::test]
    async fn a_request_appears_right_after_the_start_and_later_while_idle() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(true).await;
        let text = rig.draw()?;
        for shown in [
            "Phone a",
            "phone-a",
            "blake3:0f0f0f0f0f0f0f0f",
            "Ada (uia-1)",
            "Read the conversation",
            "Send messages",
            "Current end: not known",
            "Suggested duration: 30 days",
            "1. Later",
        ] {
            assert!(text.contains(shown), "{shown}");
        }
        rig.press(KeyCode::Esc).await?;
        assert!(!rig.prompt.is_open());
        rig.host.desk().rows.push(row('b', Kind::Join)?);
        rig.next_check().await;
        assert!(rig.draw()?.contains("Phone b"));
        Ok(())
    }

    #[tokio::test]
    async fn a_busy_chat_is_never_covered_and_the_question_comes_back() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(false).await;
        assert!(!rig.prompt.is_open());
        assert!(rig.app.session_ui.overlay.is_none());
        rig.turn(true).await;
        assert!(rig.prompt.is_open());
        rig.press(KeyCode::Char('3')).await?;
        assert!(rig.draw()?.contains("How long"));
        // A turn or another question starts.
        assert!(rig.prompt.poll(&mut rig.app, false));
        assert!(rig.app.session_ui.overlay.is_none());
        rig.turn(true).await;
        assert!(rig.draw()?.contains("Allow this access?"));
        Ok(())
    }

    #[tokio::test]
    async fn typing_and_default_keys_approve_nothing() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(true).await;
        rig.draw()?;
        // Too early, and every early key starts the delay again.
        assert_eq!(
            rig.key_after(KeyCode::Char('2'), Duration::from_millis(400)),
            Some(false)
        );
        assert_eq!(
            rig.key_after(KeyCode::Char('2'), Duration::from_millis(900)),
            Some(false)
        );
        let mut held = KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE);
        held.kind = KeyEventKind::Repeat;
        let late = Some(Instant::now() + Duration::from_secs(9));
        assert_eq!(
            rig.prompt.event(&mut rig.app, &TuiEvent::Key(held), late),
            Some(false)
        );
        assert_eq!(
            rig.prompt
                .event(&mut rig.app, &TuiEvent::Paste("2\n".into()), late),
            Some(false)
        );
        assert!(rig.app.interaction.input.is_empty());
        assert_eq!(rig.host.reviews(), 0);
        // The digit 1 and Enter both mean later.
        for code in [KeyCode::Char('1'), KeyCode::Enter] {
            let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
            rig.turn(true).await;
            rig.press(code).await?;
            assert!(!rig.prompt.is_open());
            assert_eq!(rig.host.reviews() + rig.host.decisions(), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_approval_needs_the_review_and_the_second_confirmation() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(true).await;
        rig.press(KeyCode::Char('2')).await?;
        assert_eq!((rig.host.reviews(), rig.host.decisions()), (1, 0));
        let text = rig.draw()?;
        assert!(text.contains("cannot be shown as an approval"));
        assert!(text.contains("Approve now: 30 days"));
        // Digits and letters do nothing here, and Enter goes back.
        for code in [KeyCode::Char('2'), KeyCode::Char('y')] {
            rig.press(code).await?;
            assert_eq!(rig.host.decisions(), 0);
        }
        rig.press(KeyCode::Enter).await?;
        assert!(rig.draw()?.contains("Allow this access?"));
        assert_eq!(rig.host.decisions(), 0);
        rig.press(KeyCode::Char('2')).await?;
        rig.press(KeyCode::Down).await?;
        rig.press(KeyCode::Enter).await?;
        assert_eq!(rig.host.decisions(), 1);
        assert!(!rig.prompt.is_open());
        assert!(rig.said("the approval is recorded"));
        // The gateway finished it.
        rig.host
            .desk()
            .row(&row('a', Kind::Renewal)?.id)
            .map_err(ctx("row"))?
            .state = State::Applied;
        rig.next_check().await;
        assert!(rig.said("approved and in effect"));
        assert_eq!(rig.host.decisions(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn later_hides_only_this_revision_and_only_here() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?, row('b', Kind::Renewal)?])?;
        rig.turn(true).await;
        assert!(rig.draw()?.contains("1 of 2"));
        rig.press(KeyCode::Enter).await?;
        let text = rig.draw()?;
        assert!(text.contains("2 of 2") && text.contains("Phone b"));
        rig.press(KeyCode::Esc).await?;
        rig.next_check().await;
        assert!(!rig.prompt.is_open());
        rig.host.desk().rows[0].revision = NonZeroU64::MIN.saturating_add(1);
        rig.next_check().await;
        assert!(rig.draw()?.contains("Phone a"));
        // Another server never inherits what was put off here.
        rig.press(KeyCode::Esc).await?;
        assert!(!rig.prompt.is_open());
        rig.prompt.mount(&mut rig.app, Some(one_request(true)?));
        rig.turn(true).await;
        assert!(rig.draw()?.contains("Phone a"));
        // The next start of the TUI asks for both again.
        rig.prompt.step_aside(&mut rig.app);
        rig.prompt = AccessPrompt::new(Some(Arc::clone(&rig.host) as Arc<dyn AccessSource>));
        rig.turn(true).await;
        assert!(rig.draw()?.contains("1 of 2"));
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_request_is_shown_again_and_not_decided() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(true).await;
        rig.host.desk().rows[0].revision = NonZeroU64::MIN.saturating_add(1);
        rig.press(KeyCode::Char('2')).await?;
        let text = rig.draw()?;
        assert!(text.contains("The request changed"));
        assert!(text.contains("Allow this access?"));
        assert_eq!(rig.host.decisions(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn answered_elsewhere_closes_the_question_with_a_note() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.turn(true).await;
        assert!(rig.prompt.is_open());
        rig.host.desk().rows.clear();
        rig.next_check().await;
        assert!(!rig.prompt.is_open());
        assert!(rig.said("answered or closed elsewhere"));
        Ok(())
    }

    #[tokio::test]
    async fn a_question_on_the_screen_closes_when_its_time_is_over() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?, row('b', Kind::Renewal)?])?;
        rig.turn(true).await;
        assert!(rig.draw()?.contains("Phone a"));
        let asking = rig.prompt.asking.as_mut().ok_or_else(missing("question"))?;
        assert!(asking.closing.is_some());
        asking.row.closes_unix = unix_now();
        // No new check is needed for this.
        assert!(rig.prompt.poll(&mut rig.app, true));
        assert!(rig.said("Phone a: the time for this request is over"));
        assert!(rig.draw()?.contains("Phone b"));
        assert_eq!(rig.host.reviews() + rig.host.decisions(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_reply_only_reads_the_state() -> TestResult {
        for (answer, told) in [
            (Answer::LoseReply, "the request is refused"),
            (Answer::Silent, "not known whether the decision arrived"),
        ] {
            let mut rig = Rig::new(vec![row('a', Kind::Role)?])?;
            rig.host.desk().answer = answer;
            rig.turn(true).await;
            let refuse = rig.draw()?;
            assert!(refuse.contains("5. Refuse"));
            rig.press(KeyCode::Char('5')).await?;
            rig.press(KeyCode::Down).await?;
            rig.press(KeyCode::Enter).await?;
            assert_eq!(rig.host.decisions(), 1);
            assert!(rig.said(told), "{told}");
            if answer == Answer::Silent {
                rig.host.desk().failing = false;
                rig.next_check().await;
                assert!(rig.said("nothing has been decided yet"));
                assert!(rig.prompt.is_open());
            }
            assert_eq!(rig.host.decisions(), 1);
            assert!(
                rig.host
                    .sent(|command| matches!(command, Command::Get { .. }))
                    > 0
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_device_that_may_approve_keeps_that_visibly() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.host.desk().approvals = true;
        rig.turn(true).await;
        rig.press(KeyCode::Char('2')).await?;
        assert_eq!(rig.host.reviews(), 2);
        assert!(rig.draw()?.contains("May answer approval questions: yes"));
        Ok(())
    }

    #[tokio::test]
    async fn a_connection_without_owner_rights_asks_nothing() -> TestResult {
        let mut rig = Rig::new(vec![row('a', Kind::Renewal)?])?;
        rig.host.desk().owner = false;
        rig.turn(true).await;
        assert!(!rig.prompt.is_open());
        // Another server does not inherit anything either.
        rig.host.desk().owner = true;
        rig.next_check().await;
        assert!(rig.prompt.is_open());
        rig.prompt.mount(&mut rig.app, None);
        assert!(rig.app.session_ui.overlay.is_none());
        rig.turn(true).await;
        assert!(!rig.prompt.is_open());
        Ok(())
    }

    #[test]
    fn the_role_owner_is_never_offered_and_has_no_end() -> TestResult {
        let mut owner = row('a', Kind::Renewal)?;
        owner.current_role = Some(PermissionTier::Owner);
        let assistant = owner.assistant.as_mut().ok_or_else(missing("assistant"))?;
        assistant.permissions.push(AssistantCapability::Configure);
        let asking = Asking::new(owner.clone(), None);
        assert_eq!(asking.draft.term, Term::UntilRevoked);
        assert!(asking.draft.withheld(&owner).is_empty());
        let picks = |asking: &Asking| -> Vec<Pick> {
            asking
                .options(UiLanguage::English)
                .into_iter()
                .map(|(pick, _)| pick)
                .collect()
        };
        assert!(!picks(&asking).contains(&Pick::Durations));

        // The same rights without the role Owner leave out what needs it.
        owner.current_role = Some(PermissionTier::Operator);
        let asking = Asking::new(owner.clone(), None);
        assert_eq!(
            asking.draft.withheld(&owner),
            [AssistantCapability::Configure]
        );
        assert!(
            asking
                .details(UiLanguage::English)
                .iter()
                .any(|line| line.starts_with("Only for owner devices"))
        );

        let mut asking = Asking::new(row('b', Kind::Join)?, None);
        asking.stage = Stage::Rights;
        let offered = picks(&asking);
        assert_eq!(offered.first(), Some(&Pick::Back));
        assert!(offered.contains(&Pick::Role(PermissionTier::Maintainer)));
        assert!(!offered.contains(&Pick::Role(PermissionTier::Owner)));
        assert!(offered.contains(&Pick::Approvals) && !asking.draft.approvals);

        // Without a role there is nothing to approve.
        let mut bare = row('c', Kind::Access)?;
        bare.current_role = None;
        assert_eq!(picks(&Asking::new(bare, None)), [Pick::Later, Pick::Refuse]);
        Ok(())
    }

    #[test]
    fn exact_durations_and_foreign_text_stay_exact_and_harmless() -> TestResult {
        let text = |secs| term_text(UiLanguage::English, Term::Seconds(secs));
        assert_eq!(text(DAY), "1 day");
        assert_eq!(text(365 * DAY), "1 year");
        assert_eq!(text(366 * DAY), "366 days");
        assert_eq!(text(3_600), "1 hour");
        assert_eq!(text(DAY + 3_661), "1 d 1 h 1 min 1 s");
        assert_eq!(end_text(UiLanguage::English, None), "not known");
        let mut hostile = row('a', Kind::Renewal)?;
        hostile.subject.label = "Phone\n\u{1b}[31mApproved".into();
        let lines = device_lines(UiLanguage::English, &hostile);
        assert!(lines[0].chars().all(|character| !character.is_control()));
        Ok(())
    }
}
