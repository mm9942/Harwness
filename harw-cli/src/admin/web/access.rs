//! The admin page over the request list that phone and terminal answer too.
//!
//! Every page view reads the list again. An approval is recorded only by its
//! own form, which carries exactly the choice and the digest that were shown.
//! The running gateway applies it. This process writes no pin, no registry row
//! and no permission, and it never starts or restarts the gateway.
//!
//! The Owner role is never given here. Everything blocks and takes file locks,
//! so one request runs completely on one blocking thread. The lock of the
//! enrollment store is never held during a call to the request list.
//!
//! IDs, names, keys and digests never reach a log.

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::ErrorKind,
    num::NonZeroU64,
    os::unix::fs::OpenOptionsExt as _,
    sync::Arc,
};

use harw_node_listener::DeviceRegistry;
use harw_protocol::{
    device_access::{
        Approval, AssistantAccess, Choice, DecidedBy, Decision, End, Enrollment, FailureCode, Kind,
        MAX_LABEL_CHARS, Reply as Answer, RequestId, Row, State, Term,
    },
    uia::{AssistantCapability, is_safe_display_name},
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, NodeId, PermissionTier};
use http::{Method, StatusCode};
use jiff::Timestamp;

use super::{
    App, AuthedRequest, Pending, Reply, enroll, esc, esc_name, fmt_age, lock, logout_form,
    texts::Lang, unsafe_in_name, valid_req,
};
use crate::{
    device_access::{CHANGED, LocalOwner, take_worker_lock, worker_running},
    session_listener::PEERS_FILE,
};

type Form = HashMap<String, String>;

const PAGE: u8 = 20;
/// Pages of the dashboard. They hold all open requests of a full list.
const DASHBOARD_PAGES: usize = 5;
const DASHBOARD_CLOSED: usize = 10;
/// Enough for the longest list the gateway keeps.
const ALL_PAGES: usize = 20;
/// How long a page follows a decision by itself, and how often.
const FOLLOW_SECS: i64 = 60;
const REFRESH_SECS: u32 = 3;

const HOUR: u32 = 3600;
const DAY: u32 = 24 * HOUR;
const YEAR: u32 = 365 * DAY;
/// The durations every page offers.
const TERMS: [Term; 7] = [
    Term::Seconds(12 * HOUR),
    Term::Seconds(DAY),
    Term::Seconds(7 * DAY),
    Term::Seconds(30 * DAY),
    Term::Seconds(90 * DAY),
    Term::Seconds(YEAR),
    Term::UntilRevoked,
];
/// Offered first while there is no list that holds the stored default.
const FIRST_TERM: Term = Term::Seconds(30 * DAY);
const UNTIL_REVOKED: &str = "until_revoked";

const ROLES: [PermissionTier; 3] = [
    PermissionTier::Observer,
    PermissionTier::Operator,
    PermissionTier::Maintainer,
];

/// Why the request list did not do what was asked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// The request or the device is no longer what was shown.
    Changed,
    Missing,
    /// Busy. Nothing was decided.
    Later,
    Unreadable,
    /// Refused. Nothing was changed.
    Refused,
    /// A decision that may or may not have been recorded.
    Unknown,
}

#[derive(Clone, Copy)]
enum Step {
    Read,
    /// Before a decision: propose and review.
    Prepare,
    Decide,
}

fn trouble(step: Step, error: &HostError) -> Trouble {
    match (step, error) {
        (_, HostError::NotFound) => Trouble::Missing,
        (Step::Prepare | Step::Decide, HostError::Busy(text)) if text == CHANGED => {
            Trouble::Changed
        }
        (_, HostError::Busy(_)) => Trouble::Later,
        (Step::Decide, HostError::Storage(_) | HostError::Driver(_)) => Trouble::Unknown,
        (Step::Read, _) | (Step::Prepare, HostError::Storage(_) | HostError::Driver(_)) => {
            Trouble::Unreadable
        }
        (
            Step::Prepare | Step::Decide,
            HostError::Denied(_)
            | HostError::Revoked
            | HostError::Protocol(_)
            | HostError::HelloRequired
            | HostError::ToolRefused { .. }
            | HostError::NotImplemented(_),
        ) => Trouble::Refused,
    }
}

fn read(error: HostError) -> Trouble {
    trouble(Step::Read, &error)
}

fn prepare(error: HostError) -> Trouble {
    trouble(Step::Prepare, &error)
}

fn decide(error: HostError) -> Trouble {
    trouble(Step::Decide, &error)
}

fn explain(trouble: Trouble) -> (StatusCode, &'static str) {
    match trouble {
        Trouble::Changed => (StatusCode::CONFLICT, "admin_access.changed"),
        Trouble::Missing => (StatusCode::NOT_FOUND, "admin_access.missing"),
        Trouble::Later => (StatusCode::SERVICE_UNAVAILABLE, "admin_access.later"),
        Trouble::Unreadable => (StatusCode::SERVICE_UNAVAILABLE, "admin_access.unreadable"),
        Trouble::Refused => (StatusCode::CONFLICT, "admin_access.not_possible"),
        Trouble::Unknown => (StatusCode::SERVICE_UNAVAILABLE, "admin_access.unknown"),
    }
}

fn kind_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Renewal => "admin_access.kind_renewal",
        Kind::Access => "admin_access.kind_access",
        Kind::Role => "admin_access.kind_role",
        Kind::Join => "admin_access.kind_join",
    }
}

fn state_key(state: State) -> &'static str {
    match state {
        State::Open => "admin_access.state_open",
        State::Applying => "admin_access.state_applying",
        State::Applied => "admin_access.state_applied",
        State::Refused => "admin_access.state_refused",
        State::Superseded => "admin_access.state_superseded",
        State::Lapsed => "admin_access.state_lapsed",
        State::Failed => "admin_access.state_failed",
    }
}

fn role_key(role: PermissionTier) -> &'static str {
    match role {
        PermissionTier::Observer => "admin_access.role_observer",
        PermissionTier::Operator => "admin_access.role_operator",
        PermissionTier::Maintainer => "admin_access.role_maintainer",
        PermissionTier::Owner => "admin_access.role_owner",
    }
}

fn failure_key(failure: FailureCode) -> &'static str {
    match failure {
        FailureCode::SubjectChanged => "admin_access.failure_subject_changed",
        FailureCode::Revoked => "admin_access.failure_revoked",
        FailureCode::RestartRequired => "admin_access.failure_restart_required",
        FailureCode::Storage => "admin_access.failure_storage",
        FailureCode::Internal => "admin_access.failure_internal",
    }
}

fn right_key(right: AssistantCapability) -> &'static str {
    match right {
        AssistantCapability::Discover => "admin_access.right_discover",
        AssistantCapability::ReadConversation => "admin_access.right_read_conversation",
        AssistantCapability::SendMessage => "admin_access.right_send_message",
        AssistantCapability::Configure => "admin_access.right_configure",
        AssistantCapability::ObserveActivity => "admin_access.right_observe_activity",
        AssistantCapability::SteerTasks => "admin_access.right_steer_tasks",
        AssistantCapability::DelegateTasks => "admin_access.right_delegate_tasks",
        AssistantCapability::CancelTasks => "admin_access.right_cancel_tasks",
        AssistantCapability::ManageMemory => "admin_access.right_manage_memory",
        AssistantCapability::ManageDevices => "admin_access.right_manage_devices",
        AssistantCapability::ManageTriggers => "admin_access.right_manage_triggers",
        AssistantCapability::ReadPersonaRevision => "admin_access.right_read_persona_revision",
        AssistantCapability::ManageLifecycle => "admin_access.right_manage_lifecycle",
    }
}

const fn yes_no(value: bool) -> &'static str {
    if value {
        "admin_access.yes"
    } else {
        "admin_access.no"
    }
}

/// The value of a role in a form. Owner is not among them.
fn role_value(role: PermissionTier) -> &'static str {
    crate::device_cmd::tier_name(role)
}

fn role_from(name: &str) -> Option<PermissionTier> {
    ROLES.into_iter().find(|role| role_value(*role) == name)
}

fn term_value(term: Term) -> String {
    match term {
        Term::Seconds(seconds) => seconds.to_string(),
        Term::UntilRevoked => UNTIL_REVOKED.to_owned(),
    }
}

/// `None` for a value that is no duration or outside the limits.
fn term_from(value: Option<&String>, proposed: Term) -> Option<Term> {
    let term = match value.map(String::as_str) {
        None => proposed,
        Some(UNTIL_REVOKED) => Term::UntilRevoked,
        Some(seconds) => Term::Seconds(seconds.parse().ok()?),
    };
    term.validate().is_ok().then_some(term)
}

fn now() -> i64 {
    Timestamp::now().as_second()
}

fn time(unix: i64) -> String {
    Timestamp::from_second(unix).map_or_else(
        |_| "?".to_owned(),
        |time| time.strftime("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

fn restart_required(row: &Row) -> bool {
    row.decision.as_ref().and_then(|decision| decision.failure)
        == Some(FailureCode::RestartRequired)
}

/// Whether the decision was recorded within the last minute.
fn just_decided(row: &Row) -> bool {
    row.decision
        .as_ref()
        .is_some_and(|decision| (0..FOLLOW_SECS).contains(&now().saturating_sub(decision.at_unix)))
}

const fn is_open(row: &Row) -> bool {
    matches!(row.state, State::Open | State::Applying)
}

fn address(id: &RequestId) -> String {
    format!("/access?id={}", id.as_str())
}

/// The request list takes only names that are safe to show.
fn clean_name(name: &str) -> String {
    let visible: String = name.chars().filter(|c| !unsafe_in_name(*c)).collect();
    let short: String = visible.trim().chars().take(MAX_LABEL_CHARS).collect();
    let short = short.trim();
    if is_safe_display_name(short) {
        short.to_owned()
    } else {
        "device".to_owned()
    }
}

fn enrollment_of(pending: &Pending) -> Option<Enrollment> {
    let enrollment = Enrollment {
        label: clean_name(&pending.label),
        node: NodeId::try_from_str(pending.node_id.as_str()).ok()?,
        public_key_hex: data_encoding::HEXLOWER.encode(&pending.public_key),
    };
    enrollment.validate().is_ok().then_some(enrollment)
}

/// `value` must be escaped already.
fn table_row(name: &str, value: &str) -> String {
    format!("<tr><th>{name}</th><td>{value}</td></tr>")
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
        esc(value)
    )
}

fn option(value: &str, text: &str, selected: bool) -> String {
    let selected = if selected { " selected" } else { "" };
    format!("<option value=\"{}\"{selected}>{text}</option>", esc(value))
}

fn checkbox(name: &str, text: &str, checked: bool) -> String {
    let checked = if checked { " checked" } else { "" };
    format!(
        "<label><input type=\"checkbox\" name=\"{name}\" value=\"on\"{checked}>{text}</label>"
    )
}

/// Rows of the request list, open ones first, then the closed ones from the
/// newest to the oldest.
#[derive(Default)]
struct Listed {
    rows: Vec<Row>,
    defaults: Vec<(PermissionTier, Term)>,
}

impl Listed {
    /// The latest request to add this device.
    fn join_of(&self, node: &str) -> Option<&Row> {
        self.rows.iter().find(|row| is_join_of(row, node))
    }
}

fn is_join_of(row: &Row, node: &str) -> bool {
    row.kind == Kind::Join && row.subject.node.as_str() == node
}

/// Answer one request of a signed-in admin. The CSRF token of a form has been
/// checked.
pub(super) async fn answer(
    app: &Arc<App>,
    request: &AuthedRequest<'_>,
    form: Form,
    csrf: &str,
) -> Reply {
    let visit = Visit {
        app: Arc::clone(app),
        ip: request.ip.to_owned(),
        csrf: csrf.to_owned(),
        lang: Lang::accepted(request.headers),
    };
    let lost = Visit {
        app: Arc::clone(app),
        ip: String::new(),
        csrf: csrf.to_owned(),
        lang: visit.lang,
    };
    let get = request.method == Method::GET;
    let (path, query) = (request.path.to_owned(), request.query.clone());
    tokio::task::spawn_blocking(move || visit.handle(get, &path, &query, &form))
        .await
        // The task ended without an answer. A decision may be recorded.
        .unwrap_or_else(|_| {
            lost.message(
                StatusCode::INTERNAL_SERVER_ERROR,
                if get {
                    "admin_access.unreadable"
                } else {
                    "admin_access.unknown"
                },
            )
        })
}

/// One request, on one blocking thread.
struct Visit {
    app: Arc<App>,
    ip: String,
    csrf: String,
    lang: Lang,
}

impl Visit {
    fn handle(&self, get: bool, path: &str, query: &Form, form: &Form) -> Reply {
        let result = match (get, path) {
            (true, "/") => Ok(self.dashboard()),
            (true, "/enroll") => self.enroll(query),
            (true, "/access") => self.show(query),
            (false, "/approve") => self.approve(form),
            (false, "/reject") => self.reject(form),
            (false, "/access/review") => self.review(form),
            (false, "/access/decide") => self.decide(form),
            (false, "/access/refuse") => self.refuse(form),
            _ => Ok(Reply::not_found()),
        };
        result.unwrap_or_else(|reply| reply)
    }

    // ── The request list ────────────────────────────────────────────────

    fn owner(&self) -> Result<LocalOwner, HostError> {
        // Locks and list must belong to the same profile, also when another
        // one became active after the start of this service.
        let current = crate::session_serve_remote::remote_state_dir(&self.app.home);
        if current.as_ref() != Ok(&self.app.remote_dir) {
            return Err(HostError::Denied("the active profile has changed".into()));
        }
        LocalOwner::open(&self.app.home, DecidedBy::Admin)
    }

    /// Run the calls of one step that need a gateway for their effect.
    ///
    /// `take_worker_lock` answers `None` while a gateway runs, the normal case.
    /// Without one the lock is held only during this call and lets a decision
    /// be recorded. The next gateway start completes it. This process never
    /// applies a decision, so it calls neither `apply_waiting_at_start` nor
    /// `finish`. A lock that cannot be checked refuses everything.
    fn with_worker<T>(
        &self,
        call: impl FnOnce(&LocalOwner) -> Result<T, Trouble>,
    ) -> Result<T, Trouble> {
        let _turn = lock(&self.app.owner_calls);
        let owner = self.owner().map_err(prepare)?;
        let _worker = take_worker_lock(&self.app.remote_dir).map_err(prepare)?;
        call(&owner)
    }

    /// Without the directory no gateway has run yet, so there is no list.
    fn no_gateway_yet(&self) -> bool {
        matches!(
            self.app.remote_dir.symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        )
    }

    fn row(&self, id: &RequestId) -> Result<Row, Trouble> {
        match self
            .owner()
            .and_then(|owner| owner.get(id.clone()))
            .map_err(read)?
        {
            Answer::Row { row, .. } => Ok(row),
            Answer::Page(_) | Answer::Reviewed { .. } => Err(Trouble::Unreadable),
        }
    }

    fn listed(&self, pages: usize, enough: impl Fn(&[Row]) -> bool) -> Result<Listed, Trouble> {
        let mut listed = Listed::default();
        if self.no_gateway_yet() {
            return Ok(listed);
        }
        let owner = self.owner().map_err(read)?;
        let mut after = None;
        for _ in 0..pages {
            let Answer::Page(page) = owner.page(after, PAGE).map_err(read)? else {
                return Err(Trouble::Unreadable);
            };
            listed.defaults = page.defaults;
            listed.rows.extend(page.rows);
            after = page.more;
            if after.is_none() || enough(&listed.rows) {
                break;
            }
        }
        Ok(listed)
    }

    fn joins_of(&self, node: &str) -> Result<Listed, Trouble> {
        self.listed(ALL_PAGES, |rows| {
            rows.iter().any(|row| is_join_of(row, node))
        })
    }

    /// The device may answer approvals. A request about an enrolled device
    /// must repeat its present value, so a guess is never possible.
    fn approvals(&self, row: &Row) -> Result<bool, Trouble> {
        if row.kind == Kind::Join {
            return Ok(false);
        }
        let scan = enroll::approval_scan(&DeviceRegistry::new(&self.app.remote_dir))
            .map_err(|_| Trouble::Unreadable)?;
        let mut found = scan.known().filter(|record| {
            record.node_id == row.subject.node && record.device == row.subject.device
        });
        match (found.next(), found.next()) {
            (Some(record), None) => Ok(record.approve_optin),
            _ => Err(Trouble::Changed),
        }
    }

    /// Whether the registry has this device, also a revoked or an ended one.
    fn known(&self, node: &str) -> Result<bool, Trouble> {
        let scan = enroll::approval_scan(&DeviceRegistry::new(&self.app.remote_dir))
            .map_err(|_| Trouble::Unreadable)?;
        Ok(scan
            .known()
            .any(|record| record.node_id.as_str() == node || record.device.as_str() == node))
    }

    /// Before the first device there is no pin file, but reviewing a request
    /// and starting a gateway both need one. An empty one gives nobody access.
    /// An existing file is never touched, nor anything of a running gateway.
    fn prepare_first_device(&self) -> Result<(), Trouble> {
        let dir = &self.app.remote_dir;
        if self.no_gateway_yet() {
            crate::session_serve::private_dir(dir).map_err(|_| Trouble::Unreadable)?;
        }
        let path = dir.join(PEERS_FILE);
        match path.symlink_metadata() {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(Trouble::Unreadable),
        }
        let _turn = lock(&self.app.owner_calls);
        let Some(_worker) = take_worker_lock(dir).map_err(prepare)? else {
            return Ok(());
        };
        // Both guards end here, before the request list takes its own.
        let _policy = DeviceRegistry::new(dir)
            .lock_policy_for_write()
            .map_err(|_| Trouble::Unreadable)?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file
                .sync_all()
                .and_then(|()| File::open(dir)?.sync_all())
                .map_err(|_| Trouble::Unreadable),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(_) => Err(Trouble::Unreadable),
        }
    }

    // ── The enrollment store ────────────────────────────────────────────

    fn pending(&self, id: &str) -> Option<Pending> {
        if !valid_req(id) {
            return None;
        }
        lock(&self.app.enroll).get(id)
    }

    fn pending_of(&self, node: &str) -> Option<Pending> {
        let waiting = lock(&self.app.enroll).list();
        waiting.into_iter().find(|pending| pending.node_id == node)
    }

    // ── Building blocks ─────────────────────────────────────────────────

    fn text(&self, key: &'static str) -> String {
        self.lang.text(key)
    }

    fn page(
        &self,
        status: StatusCode,
        title: &'static str,
        body: &str,
        refresh: Option<(u32, &str)>,
    ) -> Reply {
        let html = format!(
            "<h1>{}</h1>{body}<p><a href=\"/\">{}</a></p>{}",
            self.text(title),
            self.text("admin_access.back"),
            logout_form(&self.csrf, self.lang.raw("admin_access.logout"))
        );
        Reply::html_in(
            self.lang.code(),
            status,
            self.lang.raw(title),
            &html,
            refresh,
        )
    }

    fn message(&self, status: StatusCode, text: &'static str) -> Reply {
        self.page(status, "admin_access.title", &self.error(text), None)
    }

    fn error(&self, text: &'static str) -> String {
        format!("<p class=\"err\">{}</p>", self.text(text))
    }

    fn invalid(&self) -> Reply {
        self.message(StatusCode::BAD_REQUEST, "admin_access.invalid")
    }

    fn failed(&self, trouble: Trouble) -> Reply {
        let (status, text) = explain(trouble);
        self.message(status, text)
    }

    fn restart_command(&self) -> String {
        format!(
            "systemctl --user restart {}",
            self.app.admin.gateway_unit
        )
    }

    /// What the admin must know about the gateway, or `None` while it runs.
    fn gateway_state(&self, restart_required: bool) -> Option<&'static str> {
        if restart_required {
            return Some("admin_access.restart_required");
        }
        if self.no_gateway_yet() {
            return Some("admin_access.no_gateway");
        }
        let _turn = lock(&self.app.owner_calls);
        match worker_running(&self.app.remote_dir) {
            Ok(true) => None,
            Ok(false) => Some("admin_access.no_gateway"),
            Err(_) => Some("admin_access.gateway_unknown"),
        }
    }

    fn gateway_note(&self, restart_required: bool) -> String {
        let command = format!("<code>{}</code>", esc(&self.restart_command()));
        self.gateway_state(restart_required)
            .map(|key| {
                format!(
                    "<p class=\"muted\">{}</p>",
                    self.lang.fill(key, &[("command", &command)])
                )
            })
            .unwrap_or_default()
    }

    fn term(&self, term: Term) -> String {
        let seconds = match term {
            Term::UntilRevoked => return self.text("admin_access.term_until_revoked"),
            Term::Seconds(seconds) => seconds,
        };
        // The largest unit that states the duration exactly.
        let (key, count) = match seconds {
            YEAR => ("admin_access.term_year", 1),
            DAY => ("admin_access.term_day", 1),
            HOUR => ("admin_access.term_hour", 1),
            _ if seconds % DAY == 0 => ("admin_access.term_days", seconds / DAY),
            _ if seconds % HOUR == 0 => ("admin_access.term_hours", seconds / HOUR),
            _ if seconds % 60 == 0 => ("admin_access.term_minutes", seconds / 60),
            _ => ("admin_access.term_seconds", seconds),
        };
        self.lang.fill(key, &[("count", &count.to_string())])
    }

    fn end(&self, end: End) -> String {
        match end {
            End::UntilRevoked => self.text("admin_access.term_until_revoked"),
            End::At(unix) if unix <= now() => self
                .lang
                .fill("admin_access.ended_at", &[("time", &time(unix))]),
            End::At(unix) => time(unix),
        }
    }

    fn rights(&self, rights: &[AssistantCapability]) -> String {
        rights
            .iter()
            .map(|right| self.text(right_key(*right)))
            .collect::<Vec<_>>()
            .join("<br>")
    }

    fn details(&self, row: &Row) -> String {
        let subject = &row.subject;
        let mut table = String::from("<table>");
        let mut add = |key, value: &str| table.push_str(&table_row(&self.text(key), value));
        add("admin_access.name", &esc_name(&subject.label));
        add("admin_access.device_id", &esc(subject.device.as_str()));
        add("admin_access.node_id", &esc(subject.node.as_str()));
        add(
            "admin_access.key_code",
            &format!("<b>{}</b>", esc(&subject.key_code)),
        );
        add("admin_access.kind", &self.text(kind_key(row.kind)));
        if let Some(role) = row.requested_role {
            add("admin_access.requested_role", &self.text(role_key(role)));
        }
        if let Some(assistant) = &row.assistant {
            add("admin_access.assistant", &esc_name(&assistant.name));
            add(
                "admin_access.instance",
                &esc(assistant.instance.as_str()),
            );
            add(
                "admin_access.requested_rights",
                &self.rights(&assistant.permissions),
            );
        }
        add("admin_access.created", &time(row.created_unix));
        if row.state == State::Open {
            add("admin_access.closes", &time(row.closes_unix));
        }
        table.push_str("</table>");
        table
    }

    fn decision(&self, row: &Row, decision: &Decision) -> String {
        let mut table = String::from("<table>");
        let mut add = |key, value: &str| table.push_str(&table_row(&self.text(key), value));
        match &decision.choice {
            Choice::Refuse => add(
                "admin_access.decision",
                &self.text("admin_access.decision_refused"),
            ),
            Choice::Approve(approval) => {
                add(
                    "admin_access.decision",
                    &self.text("admin_access.decision_approved"),
                );
                if let Some(role) = approval.role {
                    add("admin_access.role", &self.text(role_key(role)));
                }
                if let Some(assistant) = &approval.assistant {
                    add(
                        "admin_access.rights",
                        &self.rights(&assistant.permissions),
                    );
                }
                if row.kind == Kind::Join {
                    add(
                        "admin_access.approvals",
                        &self.text(yes_no(approval.approvals)),
                    );
                }
            }
        }
        let by = match &decision.by {
            DecidedBy::Local => "admin_access.by_local",
            DecidedBy::Admin => "admin_access.by_admin",
            DecidedBy::Device(_) => "admin_access.by_device",
        };
        add("admin_access.decided_by", &self.text(by));
        add("admin_access.decided_at", &time(decision.at_unix));
        if let Some(end) = decision.end {
            add("admin_access.valid", &self.end(end));
        }
        if let Some(failure) = decision.failure {
            add("admin_access.failure", &self.text(failure_key(failure)));
        }
        table.push_str("</table>");
        table
    }

    /// Current and new values side by side. A current value that the gateway
    /// does not state is said to be unknown here, never to be none.
    fn comparison(&self, row: &Row, before: Option<&Approval>, after: &Approval) -> String {
        let join = row.kind == Kind::Join;
        let unstated = || {
            self.text(if join {
                "admin_access.new_device"
            } else {
                "admin_access.not_stated"
            })
        };
        let role = |role: Option<PermissionTier>| {
            role.map_or_else(unstated, |role| self.text(role_key(role)))
        };
        let mut table = format!(
            "<table><tr><th></th><th>{}</th><th>{}</th></tr>",
            self.text("admin_access.current"),
            self.text("admin_access.new")
        );
        let mut add = |key, current: &str, new: &str| {
            table.push_str(&format!(
                "<tr><th>{}</th><td>{current}</td><td>{new}</td></tr>",
                self.text(key)
            ));
        };
        add(
            "admin_access.role",
            &role(row.current_role),
            &role(after.role.or(row.current_role)),
        );
        if row.assistant.is_some() {
            let current = before
                .and_then(|before| before.assistant.as_ref())
                .map_or_else(unstated, |access| self.rights(&access.permissions));
            let new = after.assistant.as_ref().map_or_else(
                || self.text("admin_access.rights_none"),
                |access| self.rights(&access.permissions),
            );
            add("admin_access.rights", &current, &new);
        }
        let approvals = self.text(yes_no(after.approvals));
        add(
            "admin_access.approvals",
            // Only the addition of a device sets this value.
            &if join { unstated() } else { approvals.clone() },
            &approvals,
        );
        add(
            "admin_access.valid",
            &row.current_end
                .map_or_else(unstated, |end| self.end(end)),
            &self.term(after.term),
        );
        table.push_str("</table>");
        table
    }

    fn term_select(&self, chosen: Term, only_until_revoked: bool) -> String {
        let mut terms = if only_until_revoked {
            vec![Term::UntilRevoked]
        } else {
            TERMS.to_vec()
        };
        if !only_until_revoked && !terms.contains(&chosen) {
            terms.insert(0, chosen);
        }
        let options: String = terms
            .into_iter()
            .map(|term| option(&term_value(term), &self.term(term), term == chosen))
            .collect();
        format!(
            "<label>{}<select name=\"term\">{options}</select></label>",
            self.text("admin_access.duration")
        )
    }

    fn role_select(&self, name: &str, chosen: PermissionTier) -> String {
        let options: String = ROLES
            .into_iter()
            .map(|role| option(role_value(role), &self.text(role_key(role)), role == chosen))
            .collect();
        format!(
            "<label>{}<select name=\"{name}\">{options}</select></label>",
            self.text("admin_access.role")
        )
    }

    fn form(&self, action: &str, fields: &str, button: &'static str, warn: bool) -> String {
        let class = if warn { " class=\"warn\"" } else { "" };
        format!(
            "<form method=\"post\" action=\"{action}\">{}{fields}<button{class} type=\"submit\">{}</button></form>",
            hidden("csrf", &self.csrf),
            self.text(button)
        )
    }

    fn row_fields(row: &Row) -> String {
        hidden("id", row.id.as_str()) + &hidden("revision", &row.revision.to_string())
    }

    /// Everything the owner may change before a new review.
    fn change_form(&self, row: &Row, chosen: Option<&Approval>) -> String {
        let mut fields = Self::row_fields(row);
        if matches!(row.kind, Kind::Role | Kind::Join) {
            let role = chosen
                .and_then(|chosen| chosen.role)
                .or(row.requested_role)
                .unwrap_or(PermissionTier::Observer);
            fields.push_str(&self.role_select("role", role));
        }
        if row.kind == Kind::Join {
            fields.push_str(&checkbox(
                "approve",
                &self.text("admin_access.approvals"),
                chosen.is_some_and(|chosen| chosen.approvals),
            ));
        }
        if let Some(shown) = &row.assistant {
            for (index, right) in shown.permissions.iter().enumerate() {
                let checked = chosen.is_none_or(|chosen| {
                    chosen
                        .assistant
                        .as_ref()
                        .is_some_and(|access| access.permissions.contains(right))
                });
                fields.push_str(&checkbox(
                    &format!("right_{index}"),
                    &self.text(right_key(*right)),
                    checked,
                ));
            }
        }
        fields.push_str(&self.term_select(
            chosen.map_or(row.proposed, |chosen| chosen.term),
            is_owner_device(row),
        ));
        format!(
            "<h2>{}</h2>{}",
            self.text("admin_access.change"),
            self.form(
                "/access/review",
                &fields,
                "admin_access.review_again",
                false
            )
        )
    }

    fn refuse_form(&self, row: &Row) -> String {
        self.form(
            "/access/refuse",
            &Self::row_fields(row),
            "admin_access.refuse",
            true,
        )
    }

    fn reload_link(&self, address: &str) -> String {
        format!(
            "<p><a class=\"btn\" href=\"{}\">{}</a></p>",
            esc(address),
            self.text("admin_access.reload")
        )
    }

    // ── Pages of one request ────────────────────────────────────────────

    /// The request as it is now. `address` is where the page is read again.
    fn row_page(
        &self,
        row: &Row,
        status: StatusCode,
        notice: Option<&'static str>,
        address: &str,
    ) -> Reply {
        match row.state {
            State::Open => {
                let choice = self.approvals(row).map(|approvals| {
                    Choice::Approve(Approval {
                        term: row.proposed,
                        role: match row.kind {
                            Kind::Role | Kind::Join => row.requested_role,
                            Kind::Renewal | Kind::Access => None,
                        },
                        approvals,
                        assistant: row.assistant.clone(),
                    })
                });
                self.review_page(row, choice, status, notice, address)
            }
            State::Applying => {
                let restart = restart_required(row);
                let refresh = (just_decided(row) && !restart).then_some((REFRESH_SECS, address));
                self.state_page(row, status, notice, address, refresh)
            }
            State::Applied
            | State::Refused
            | State::Superseded
            | State::Lapsed
            | State::Failed => self.state_page(row, status, notice, address, None),
        }
    }

    /// State and decision without any action.
    fn state_page(
        &self,
        row: &Row,
        status: StatusCode,
        notice: Option<&'static str>,
        address: &str,
        refresh: Option<(u32, &str)>,
    ) -> Reply {
        let mut body = notice.map(|text| self.error(text)).unwrap_or_default();
        body.push_str(&format!(
            "<p><b>{}</b></p>",
            self.text(state_key(row.state))
        ));
        if row.state == State::Applying {
            body.push_str(&self.gateway_note(restart_required(row)));
        }
        body.push_str(&self.details(row));
        if let Some(decision) = &row.decision {
            body.push_str(&self.decision(row, decision));
        }
        if is_open(row) {
            body.push_str(&self.reload_link(address));
        }
        self.page(status, "admin_access.title", &body, refresh)
    }

    /// The exact effect of `choice`, with the only form that records it. A
    /// choice that cannot be reviewed is shown without that form.
    fn review_page(
        &self,
        row: &Row,
        choice: Result<Choice, Trouble>,
        status: StatusCode,
        notice: Option<&'static str>,
        address: &str,
    ) -> Reply {
        let chosen = match &choice {
            Ok(Choice::Approve(approval)) => Some(approval.clone()),
            Ok(Choice::Refuse) | Err(_) => None,
        };
        let reviewed = choice.and_then(|choice| {
            self.with_worker(|owner| {
                owner
                    .review(row.id.clone(), row.revision, choice)
                    .map_err(prepare)
            })
        });
        let mut body = notice.map(|text| self.error(text)).unwrap_or_default();
        let trouble = match reviewed {
            Ok(Answer::Reviewed {
                row,
                review,
                before,
                after: Choice::Approve(after),
            }) => {
                let Ok(exact) = serde_json::to_string(&Choice::Approve(after.clone())) else {
                    return self.failed(Trouble::Refused);
                };
                body.push_str(&self.gateway_note(false));
                body.push_str(&self.details(&row));
                body.push_str(&format!("<p>{}</p>", self.text("admin_access.compare")));
                if row.needs_membership && after.assistant.is_some() {
                    body.push_str(&format!(
                        "<p><b>{}</b></p>",
                        self.text("admin_access.membership")
                    ));
                }
                body.push_str(&self.comparison(&row, before.as_ref(), &after));
                let fields = Self::row_fields(&row)
                    + &hidden("review", &review.to_string())
                    + &hidden("choice", &exact);
                body.push_str(&self.form(
                    "/access/decide",
                    &fields,
                    "admin_access.approve",
                    false,
                ));
                body.push_str(&self.refuse_form(&row));
                body.push_str(&self.change_form(&row, Some(&after)));
                return self.page(status, "admin_access.review_title", &body, None);
            }
            Ok(_) => Trouble::Unreadable,
            Err(trouble) => trouble,
        };
        let (failed, text) = explain(trouble);
        let text = match trouble {
            // The request itself is open: what it was made for has changed.
            Trouble::Changed => "admin_access.stale",
            _ => text,
        };
        let status = if status == StatusCode::OK {
            failed
        } else {
            status
        };
        body.push_str(&self.error(text));
        body.push_str(&self.details(row));
        if trouble == Trouble::Refused {
            // Another choice can still be possible.
            body.push_str(&self.refuse_form(row));
            body.push_str(&self.change_form(row, chosen.as_ref()));
        } else {
            body.push_str(&self.reload_link(address));
        }
        self.page(status, "admin_access.title", &body, None)
    }

    // ── Decisions ───────────────────────────────────────────────────────

    fn target(&self, form: &Form) -> Result<(RequestId, NonZeroU64), Reply> {
        let id = form
            .get("id")
            .filter(|id| valid_req(id))
            .and_then(|id| RequestId::parse(id).ok());
        let revision = form
            .get("revision")
            .and_then(|revision| revision.parse::<NonZeroU64>().ok());
        id.zip(revision).ok_or_else(|| self.invalid())
    }

    /// The choice of the change form for exactly this row.
    fn choice(&self, row: &Row, form: &Form) -> Result<Choice, Reply> {
        let invalid = || self.invalid();
        let role = match (row.kind, form.get("role")) {
            (Kind::Role | Kind::Join, Some(name)) => Some(role_from(name).ok_or_else(invalid)?),
            (Kind::Renewal | Kind::Access, None) => None,
            (Kind::Role | Kind::Join, None) | (Kind::Renewal | Kind::Access, Some(_)) => {
                return Err(invalid());
            }
        };
        let approvals = match (row.kind, form.get("approve").map(String::as_str)) {
            (Kind::Join, Some("on")) => true,
            (_, None) => self
                .approvals(row)
                .map_err(|trouble| self.failed(trouble))?,
            (_, Some(_)) => return Err(invalid()),
        };
        let term = term_from(form.get("term"), row.proposed).ok_or_else(invalid)?;
        let shown = row
            .assistant
            .as_ref()
            .map_or(&[][..], |assistant| assistant.permissions.as_slice());
        let mut selected = vec![false; shown.len()];
        for (name, value) in form {
            let Some(index) = name.strip_prefix("right_") else {
                continue;
            };
            let index: usize = index.parse().map_err(|_| invalid())?;
            match selected.get_mut(index) {
                Some(right) if value == "on" => *right = true,
                _ => return Err(invalid()),
            }
        }
        let permissions: Vec<AssistantCapability> = shown
            .iter()
            .zip(selected)
            .filter_map(|(right, selected)| selected.then_some(*right))
            .collect();
        let assistant = match &row.assistant {
            Some(shown) if !permissions.is_empty() => Some(AssistantAccess {
                instance: shown.instance.clone(),
                name: shown.name.clone(),
                permissions,
            }),
            _ => None,
        };
        let approval = Approval {
            term,
            role,
            approvals,
            assistant,
        };
        // An Owner device keeps its rights until revoked.
        if approval.validate().is_err() || (is_owner_device(row) && term != Term::UntilRevoked) {
            return Err(invalid());
        }
        Ok(Choice::Approve(approval))
    }

    /// Back to the page the phone waits for, otherwise to the request.
    fn after_decision(&self, row: &Row) -> Reply {
        let pending = (row.kind == Kind::Join)
            .then(|| self.pending_of(row.subject.node.as_str()))
            .flatten();
        match pending {
            Some(pending) => Reply::redirect(&format!("/enroll?req={}", pending.id)),
            None => Reply::redirect(&address(&row.id)),
        }
    }

    /// The new state after a decision that was not confirmed. It is only read,
    /// the decision is never sent again.
    fn after_trouble(&self, id: &RequestId, trouble: Trouble) -> Reply {
        let (status, text) = explain(trouble);
        match (trouble, self.row(id)) {
            (Trouble::Changed, Ok(row)) => self.row_page(&row, status, Some(text), &address(id)),
            (Trouble::Unknown, Ok(row)) => {
                self.state_page(&row, status, Some(text), &address(id), None)
            }
            _ => self.failed(trouble),
        }
    }

    fn refuse_row(&self, id: &RequestId, revision: NonZeroU64) -> Result<Row, Trouble> {
        self.with_worker(|owner| {
            let reviewed = owner
                .review(id.clone(), revision, Choice::Refuse)
                .map_err(prepare)?;
            let Answer::Reviewed { review, .. } = reviewed else {
                return Err(Trouble::Unreadable);
            };
            match owner
                .decide(id.clone(), revision, Choice::Refuse, review)
                .map_err(decide)?
            {
                Answer::Row { row, .. } => Ok(row),
                Answer::Page(_) | Answer::Reviewed { .. } => Err(Trouble::Unknown),
            }
        })
    }

    // ── Handlers ────────────────────────────────────────────────────────

    fn dashboard(&self) -> Reply {
        let listed = self.listed(DASHBOARD_PAGES, |rows| {
            rows.last().is_some_and(|row| !is_open(row))
        });
        let mut section = format!(
            "<section lang=\"{}\"><h2>{}</h2>",
            self.lang.code(),
            self.text("admin_access.requests")
        );
        let mut restart = false;
        match &listed {
            Err(trouble) => section.push_str(&self.error(explain(*trouble).1)),
            Ok(listed) if listed.rows.is_empty() => section.push_str(&format!(
                "<p class=\"muted\">{}</p>",
                self.text("admin_access.no_requests")
            )),
            Ok(listed) => {
                section.push_str(&format!(
                    "<table><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>",
                    self.text("admin_access.device"),
                    self.text("admin_access.key_code"),
                    self.text("admin_access.kind"),
                    self.text("admin_access.state")
                ));
                let closed = listed
                    .rows
                    .iter()
                    .filter(|row| !is_open(row))
                    .take(DASHBOARD_CLOSED);
                for row in listed.rows.iter().filter(|row| is_open(row)).chain(closed) {
                    restart |= row.state == State::Applying && restart_required(row);
                    section.push_str(&format!(
                        "<tr><td>{}<br><span class=\"muted\">{}</span></td><td>{}</td><td>{}</td><td>{}</td>\
<td><a class=\"btn\" href=\"{}\">{}</a></td></tr>",
                        esc_name(&row.subject.label),
                        esc(row.subject.device.as_str()),
                        esc(&row.subject.key_code),
                        self.text(kind_key(row.kind)),
                        self.text(state_key(row.state)),
                        esc(&address(&row.id)),
                        self.text("admin_access.open")
                    ));
                }
                section.push_str("</table>");
            }
        }
        section.push_str(&self.waiting(listed.as_ref().ok()));
        section.push_str("</section>");
        let hint = format!(
            "<div lang=\"{}\">{}</div>",
            self.lang.code(),
            self.gateway_note(restart)
        );
        self.app.dashboard(&self.csrf, &section, &hint)
    }

    /// Verified devices that have no request yet, or whose last one is closed.
    fn waiting(&self, listed: Option<&Listed>) -> String {
        let waiting = lock(&self.app.enroll).list();
        let mut rows = String::new();
        for pending in waiting {
            let latest = listed.and_then(|listed| listed.join_of(&pending.node_id));
            let settled =
                latest.is_some_and(|row| is_open(row) || row.state == State::Applied);
            // An unreadable registry is reported with the list of devices.
            if settled || self.known(&pending.node_id).unwrap_or(false) {
                continue;
            }
            let earlier = latest
                .map(|row| {
                    let state = self.text(state_key(row.state));
                    format!(
                        "<br><span class=\"muted\">{}</span>",
                        self.lang.fill("admin_access.earlier", &[("state", &state)])
                    )
                })
                .unwrap_or_default();
            rows.push_str(&format!(
                "<tr><td>{}<br><span class=\"muted\">{}</span>{earlier}</td><td>{}</td><td>{}</td><td>{}</td>\
<td><a class=\"btn\" href=\"/enroll?req={}\">{}</a></td></tr>",
                esc_name(&pending.label),
                esc(&pending.node_id),
                esc(&pending.fingerprint()),
                esc(&pending.ip),
                fmt_age(pending.remaining_secs()),
                esc(&pending.id),
                self.text("admin_access.open")
            ));
        }
        if rows.is_empty() {
            return String::new();
        }
        format!(
            "<h2>{}</h2><table><tr><th>{}</th><th>{}</th><th>{}</th><th>{}</th><th></th></tr>{rows}</table>",
            self.text("admin_access.waiting"),
            self.text("admin_access.device"),
            self.text("admin_access.key_code"),
            self.text("admin_access.from"),
            self.text("admin_access.time_left")
        )
    }

    fn show(&self, query: &Form) -> Result<Reply, Reply> {
        let id = query
            .get("id")
            .filter(|id| valid_req(id))
            .and_then(|id| RequestId::parse(id).ok())
            .ok_or_else(|| self.failed(Trouble::Missing))?;
        let row = self.row(&id).map_err(|trouble| self.failed(trouble))?;
        Ok(self.row_page(&row, StatusCode::OK, None, &address(&id)))
    }

    fn review(&self, form: &Form) -> Result<Reply, Reply> {
        let (id, revision) = self.target(form)?;
        let row = self.row(&id).map_err(|trouble| self.failed(trouble))?;
        // A permission index only counts for the row that was shown.
        if row.state != State::Open || row.revision != revision {
            let (status, text) = explain(Trouble::Changed);
            return Ok(self.row_page(&row, status, Some(text), &address(&id)));
        }
        let choice = self.choice(&row, form)?;
        Ok(self.review_page(&row, Ok(choice), StatusCode::OK, None, &address(&id)))
    }

    /// Send the shown choice with the shown digest, exactly once.
    fn decide(&self, form: &Form) -> Result<Reply, Reply> {
        let (id, revision) = self.target(form)?;
        let choice = form
            .get("choice")
            .and_then(|choice| serde_json::from_str::<Choice>(choice).ok())
            .filter(|choice| matches!(choice, Choice::Approve(_)) && choice.validate().is_ok())
            .ok_or_else(|| self.invalid())?;
        let review = form
            .get("review")
            .and_then(|review| review.parse::<ContentDigest>().ok())
            .ok_or_else(|| self.invalid())?;
        let decided = self.with_worker(|owner| {
            owner
                .decide(id.clone(), revision, choice, review)
                .map_err(decide)
        });
        match decided {
            Ok(Answer::Row { row, .. }) => Ok(self.after_decision(&row)),
            Ok(_) => Err(self.after_trouble(&id, Trouble::Unknown)),
            Err(trouble) => Err(self.after_trouble(&id, trouble)),
        }
    }

    fn refuse(&self, form: &Form) -> Result<Reply, Reply> {
        let (id, revision) = self.target(form)?;
        let row = self
            .refuse_row(&id, revision)
            .map_err(|trouble| self.after_trouble(&id, trouble))?;
        if row.kind == Kind::Join
            && let Some(pending) = self.pending_of(row.subject.node.as_str())
        {
            // The refusal is recorded. An entry that cannot be removed is
            // reported there and expires by itself.
            let _ = self
                .app
                .reject_enrollment(&pending.id, &self.ip, &self.csrf);
        }
        Ok(self.after_decision(&row))
    }

    fn enroll(&self, query: &Form) -> Result<Reply, Reply> {
        let pending = query
            .get("req")
            .and_then(|id| self.pending(id))
            .ok_or_else(|| {
                self.message(StatusCode::NOT_FOUND, "admin_access.enrollment_missing")
            })?;
        if pending.approval.is_some() {
            return Ok(self.app.approval_receipt(&pending, &self.csrf));
        }
        let listed = self.joins_of(&pending.node_id);
        if self.app.enrolled_exactly(&pending) {
            let just_added = listed
                .as_ref()
                .ok()
                .and_then(|listed| listed.join_of(&pending.node_id))
                .is_some_and(|row| row.state == State::Applied && just_decided(row));
            // The rest of that page is German.
            let command = self.restart_command();
            let note = self
                .gateway_state(false)
                .map(|key| Lang::De.plain(key, &[("command", &command)]))
                .unwrap_or_default();
            return Ok(self.app.enrolled_page(&pending, &note, just_added));
        }
        let listed = listed.map_err(|trouble| self.failed(trouble))?;
        match listed.join_of(&pending.node_id) {
            Some(row) if is_open(row) => {
                let address = format!("/enroll?req={}", pending.id);
                Ok(self.row_page(row, StatusCode::OK, None, &address))
            }
            earlier => Ok(self.pending_page(&pending, earlier, &listed.defaults)),
        }
    }

    /// A verified device without an open request. Nothing is created before
    /// the form is sent.
    fn pending_page(
        &self,
        pending: &Pending,
        earlier: Option<&Row>,
        defaults: &[(PermissionTier, Term)],
    ) -> Reply {
        let mut body = String::from("<table>");
        for (key, value) in [
            ("admin_access.name", esc_name(&pending.label)),
            ("admin_access.node_id", esc(&pending.node_id)),
            (
                "admin_access.key_code",
                format!("<b>{}</b>", esc(&pending.fingerprint())),
            ),
            ("admin_access.from", esc(&pending.ip)),
            ("admin_access.time_left", fmt_age(pending.remaining_secs())),
        ] {
            body.push_str(&table_row(&self.text(key), &value));
        }
        body.push_str("</table>");
        if let Some(row) = earlier {
            let state = self.text(state_key(row.state));
            body.push_str(&format!(
                "<p>{}</p>",
                self.lang.fill("admin_access.earlier", &[("state", &state)])
            ));
            if let Some(failure) = row.decision.as_ref().and_then(|decision| decision.failure) {
                body.push_str(&self.error(failure_key(failure)));
            }
        }
        let (status, refusal) = match self.known(&pending.node_id) {
            Ok(false) => (StatusCode::OK, None),
            Ok(true) => (StatusCode::OK, Some("admin_access.already_known")),
            Err(trouble) => {
                let (status, text) = explain(trouble);
                (status, Some(text))
            }
        };
        if let Some(text) = refusal {
            body.push_str(&self.error(text));
            return self.page(status, "admin_access.title", &body, None);
        }
        let role = PermissionTier::Observer;
        let term = defaults
            .iter()
            .find(|(of, _)| *of == role)
            .map_or(FIRST_TERM, |(_, term)| *term);
        let id = hidden("req", &pending.id);
        body.push_str(&self.gateway_note(false));
        body.push_str(&format!("<p>{}</p>", self.text("admin_access.compare")));
        let fields = format!(
            "{id}{}{}{}",
            self.role_select("tier", role),
            checkbox("approve", &self.text("admin_access.approvals"), false),
            self.term_select(term, false)
        );
        body.push_str(&self.form("/approve", &fields, "admin_access.review", false));
        body.push_str(&self.form("/reject", &id, "admin_access.refuse", true));
        self.page(status, "admin_access.title", &body, None)
    }

    /// Put a verified device on the request list and show the review. Only the
    /// form of that review records the approval.
    fn approve(&self, form: &Form) -> Result<Reply, Reply> {
        let role = form
            .get("tier")
            .and_then(|name| role_from(name))
            .ok_or_else(|| self.invalid())?;
        let approvals = match form.get("approve").map(String::as_str) {
            None => false,
            Some("on") => true,
            Some(_) => return Err(self.invalid()),
        };
        // The proposed duration of the row replaces a missing one below.
        let term = match form.get("term") {
            None => None,
            given => Some(term_from(given, FIRST_TERM).ok_or_else(|| self.invalid())?),
        };
        let pending = form
            .get("req")
            .and_then(|id| self.pending(id))
            .ok_or_else(|| {
                self.message(StatusCode::NOT_FOUND, "admin_access.enrollment_missing")
            })?;
        if pending.approval.is_some() {
            return Ok(self.app.approval_receipt(&pending, &self.csrf));
        }
        let enrollment = enrollment_of(&pending).ok_or_else(|| self.invalid())?;
        self.prepare_first_device()
            .map_err(|trouble| self.failed(trouble))?;
        let proposed =
            self.with_worker(|owner| owner.propose(enrollment).map_err(prepare));
        let row = match proposed {
            Ok(Answer::Row { row, .. }) => row,
            Ok(_) => return Err(self.failed(Trouble::Unreadable)),
            Err(Trouble::Refused) if self.known(&pending.node_id) == Ok(true) => {
                return Err(self.message(StatusCode::CONFLICT, "admin_access.already_known"));
            }
            Err(trouble) => return Err(self.failed(trouble)),
        };
        let address = format!("/enroll?req={}", pending.id);
        // Someone else approved it in the meantime.
        if row.state != State::Open {
            let (status, text) = explain(Trouble::Changed);
            return Ok(self.row_page(&row, status, Some(text), &address));
        }
        let choice = Choice::Approve(Approval {
            term: term.unwrap_or(row.proposed),
            role: Some(role),
            approvals,
            assistant: None,
        });
        Ok(self.review_page(&row, Ok(choice), StatusCode::OK, None, &address))
    }

    fn reject(&self, form: &Form) -> Result<Reply, Reply> {
        let pending = form.get("req").and_then(|id| self.pending(id));
        let Some(pending) = pending.filter(|pending| pending.approval.is_none()) else {
            return Ok(Reply::redirect("/"));
        };
        let listed = self
            .joins_of(&pending.node_id)
            .map_err(|trouble| self.failed(trouble))?;
        if let Some(row) = listed.join_of(&pending.node_id) {
            match row.state {
                // Only a recorded refusal removes the waiting device.
                State::Open => {
                    self.refuse_row(&row.id, row.revision)
                        .map_err(|trouble| self.after_trouble(&row.id, trouble))?;
                }
                State::Applying => {
                    let (status, text) = explain(Trouble::Changed);
                    let address = format!("/enroll?req={}", pending.id);
                    return Ok(self.row_page(row, status, Some(text), &address));
                }
                State::Applied
                | State::Refused
                | State::Superseded
                | State::Lapsed
                | State::Failed => {}
            }
        }
        self.app
            .reject_enrollment(&pending.id, &self.ip, &self.csrf)?;
        Ok(Reply::redirect("/"))
    }
}

/// An Owner device whose role stays as it is.
fn is_owner_device(row: &Row) -> bool {
    matches!(row.kind, Kind::Renewal | Kind::Access)
        && row.current_role == Some(PermissionTier::Owner)
}
