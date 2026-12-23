//! Rules the assistant works under in the background. Nothing is kept here:
//! every answer carries what the next step repeats. A stop applies at once.
//! Any other change needs a preview of the host and a fresh code from the
//! enrolled device, which sees the same lines as the page. A change without an
//! answer stays uncertain and is never sent again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::session_wire::{StepUpChallenge, StepUpConfirmParams};
use harw_session_host::stepup::stepup_hash;
use harw_tui::hosted::HostedConnector as _;
use harw_types::SessionId;
use harwness_sdk::{
    AssistantBackgroundMode as Mode, AssistantBudgetResource as Resource,
    AssistantNoticeKind as Kind, AssistantPolicyAction as Call, AssistantPolicyBudget as Budget,
    AssistantPolicyChange as Change, AssistantPolicyDeletion as Deletion,
    AssistantPolicyReply as Reply, AssistantPolicyRequest as Request,
    AssistantPolicyResult as Outcome, AssistantPolicyRetention as Retention,
    AssistantPolicySettings as Settings, AssistantPolicyUsage as Usage,
    AssistantPolicyView as View, AssistantResearchMode as Research, SdkError,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing};
use super::{Handled, Slot};
use crate::session_listener::decode_hex;

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |operation| operation["op"] == "apply",
    run,
};

const LEASE: Duration = Duration::from_secs(90);
/// The only action a step-up of this function may name.
const STEP_UP_ACTION: &str = "assistant.policy";
/// The enrolled device keeps the whole review in one small file.
const MAX_SUMMARY_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    /// Stops all background work at once and without a code.
    Pause {
        sharing: String,
    },
    Preview {
        sharing: String,
        expected: String,
        change: Wish,
    },
    Apply {
        confirm: Confirm,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Replace { settings: Box<Wishes> },
    Resume {},
}

/// A member that must be present and may be null. A missing one is refused,
/// which a plain `Option` would read as null. So this is not `transparent`:
/// serde asks for a newtype here and has none to give for a missing member.
#[derive(Clone, Deserialize, Serialize)]
struct Nullable<T>(Option<T>);

/// The settings that a page can change. Every member must be present, because
/// a forgotten list or limit would lift a restriction. The page only
/// shows the age limit for memories and sends it back unchanged.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Wishes {
    background: Mode,
    memory_capture: bool,
    research: Research,
    topics: Nullable<Vec<String>>,
    sources: Nullable<Vec<String>>,
    projects: Nullable<Vec<String>>,
    sessions: Nullable<Vec<SessionId>>,
    budget: Amounts,
    research_days: Nullable<u16>,
    notice_days: Nullable<u16>,
    quiet_notices: Vec<Kind>,
}

/// Exact decimal text, because JavaScript would round it. Null is no limit.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Amounts {
    model_calls: Nullable<String>,
    tokens: Nullable<String>,
    cost_micro_usd: Nullable<String>,
    wall_seconds: Nullable<String>,
    web_requests: Nullable<String>,
    wakes: Nullable<String>,
    concurrent: Nullable<String>,
}

impl Amounts {
    fn new(budget: &Budget) -> Self {
        fn text(value: Option<impl ToString>) -> Nullable<String> {
            Nullable(value.map(|value| value.to_string()))
        }
        Self {
            model_calls: text(budget.model_calls),
            tokens: text(budget.tokens),
            cost_micro_usd: text(budget.cost_micro_usd),
            wall_seconds: text(budget.wall_seconds),
            web_requests: text(budget.web_requests),
            wakes: text(budget.wakes),
            concurrent: text(budget.concurrent),
        }
    }

    fn budget(&self) -> Result<Budget> {
        Ok(Budget {
            model_calls: amount(self.model_calls.0.as_deref())?,
            tokens: amount(self.tokens.0.as_deref())?,
            cost_micro_usd: amount(self.cost_micro_usd.0.as_deref())?,
            wall_seconds: amount(self.wall_seconds.0.as_deref())?,
            web_requests: amount(self.web_requests.0.as_deref())?,
            wakes: amount(self.wakes.0.as_deref())?,
            concurrent: amount(self.concurrent.0.as_deref())?,
        })
    }
}

impl Wishes {
    fn new(settings: &Settings) -> Self {
        Self {
            background: settings.background,
            memory_capture: settings.memory_capture,
            research: settings.research,
            topics: Nullable(settings.topics.clone()),
            sources: Nullable(settings.sources.clone()),
            projects: Nullable(settings.projects.clone()),
            sessions: Nullable(settings.sessions.clone()),
            budget: Amounts::new(&settings.budget),
            research_days: Nullable(settings.retention.research_days),
            notice_days: Nullable(settings.retention.notice_days),
            quiet_notices: settings.quiet_notices.clone(),
        }
    }

    /// The complete settings with the age limit that travels along unchanged.
    fn settings(&self, memory_days: Option<u16>) -> Result<Settings> {
        let settings = Settings {
            background: self.background,
            memory_capture: self.memory_capture,
            research: self.research,
            topics: self.topics.0.clone(),
            sources: self.sources.0.clone(),
            projects: self.projects.0.clone(),
            sessions: self.sessions.0.clone(),
            budget: self.budget.budget()?,
            retention: Retention {
                memory_days,
                research_days: self.research_days.0,
                notice_days: self.notice_days.0,
            },
            quiet_notices: self.quiet_notices.clone(),
        };
        settings.validate().map_err(|_| Failure::Invalid)?;
        Ok(settings)
    }
}

impl Wish {
    fn change(&self, memory_days: Option<u16>) -> Result<Change> {
        Ok(match self {
            Self::Replace { settings } => Change::Replace {
                settings: Box::new(settings.settings(memory_days)?),
            },
            Self::Resume {} => Change::Resume,
        })
    }
}

/// Everything that the confirmation repeats. The browser returns it unchanged.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    sharing: String,
    expected: String,
    change: Wish,
    /// From the settings the host had when it made this review.
    memory_days: Option<u16>,
    review: String,
    review_until: String,
    step_up: Option<StepUpConfirmParams>,
    handle: String,
}

impl Confirm {
    fn until(&self) -> Result<Timestamp> {
        self.review_until
            .parse::<Timestamp>()
            .ok()
            .filter(|until| until.to_string() == self.review_until)
            .ok_or(Failure::Invalid)
    }

    fn call(&self) -> Result<Call> {
        Ok(Call::Apply {
            expected: number(&self.expected)?,
            change: self.change.change(self.memory_days)?,
            review: self.review.clone(),
            review_until: self.until()?,
            step_up: self.step_up.clone(),
        })
    }
}

/// One limit as exact decimal text. A sign, a space or another spelling is
/// refused and never read as zero.
fn amount<T: std::str::FromStr + ToString>(text: Option<&str>) -> Result<Option<T>> {
    text.map(|text| {
        text.parse::<T>()
            .ok()
            .filter(|number| number.to_string() == text)
            .ok_or(Failure::Invalid)
    })
    .transpose()
}

/// A revision has the same exact form. Zero means never set.
fn number(text: &str) -> Result<u64> {
    amount::<u64>(Some(text))?
        .filter(|number| *number < u64::MAX)
        .ok_or(Failure::Invalid)
}

fn revision(text: &str) -> Result<NonZeroU64> {
    NonZeroU64::new(number(text)?).ok_or(Failure::Invalid)
}

/// The host decides about the release, so this is only a candidate.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [
            Capability::Discover,
            Capability::ReadConversation,
            Capability::SendMessage,
            Capability::Configure,
        ]
        .iter()
        .all(|right| grant.capabilities.contains(right))
    })
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(visit(session, home, access, operation))
}

async fn visit(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
) -> Result<Value> {
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    let grant = session
        .permissions
        .as_ref()
        .ok_or(Failure::Unsupported)?
        .grant_revision;
    match operation {
        Operation::Open {} => {
            let (reply, start) = match exchange(session, home, grant, None, Call::Inspect).await? {
                Ok(answer) => answer,
                Err(status) => return Ok(json!({"status":status})),
            };
            let Outcome::View { view } = &reply.result else {
                return Err(Failure::Changed);
            };
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(page(&reply, view, left))
        }
        Operation::Pause { sharing } => {
            // An open message must be settled before a change.
            if session.chat.pending() {
                return Err(Failure::Unknown);
            }
            let sharing = Some(revision(&sharing)?);
            match exchange(session, home, grant, sharing, Call::Pause).await? {
                Ok((reply, _)) => settled(&reply.result, true),
                Err(status) => Ok(json!({"status":status})),
            }
        }
        Operation::Preview {
            sharing,
            expected,
            change,
        } => {
            let step = (revision(&sharing)?, number(&expected)?);
            preview(session, home, grant, step, change).await
        }
        Operation::Apply { confirm } => {
            let code = access.code.as_deref();
            apply(session, home, code, grant, &confirm).await
        }
    }
}

/// Reads the rules first. The part that a page cannot change comes from there,
/// and so does the comparison that the owner sees.
async fn preview(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    (sharing, expected): (NonZeroU64, u64),
    wish: Wish,
) -> Result<Value> {
    let read = exchange(session, home, grant, Some(sharing), Call::Inspect).await?;
    let (reply, _) = match read {
        Ok(answer) => answer,
        Err(status) => return Ok(json!({"status":status})),
    };
    let Outcome::View { view } = &reply.result else {
        return Err(Failure::Changed);
    };
    let Some(base) = view
        .settings
        .as_ref()
        .filter(|_| reply.policy_revision == Some(expected))
    else {
        return Ok(json!({"status":"conflict"}));
    };
    if !reply.writable {
        return Ok(json!({"status":"protected"}));
    }
    let memory_days = base.retention.memory_days;
    let (wish, mut lines) = match wish {
        Wish::Replace { settings } => {
            let Some((next, lines)) = settings.settings(memory_days).ok().map(|next| {
                let next = settled_order(next, base);
                let lines = differences(base, &next);
                (next, lines)
            }) else {
                return Ok(json!({"status":"invalid"}));
            };
            if next == *base {
                return Ok(json!({"status":"unchanged"}));
            }
            let settings = Box::new(Wishes::new(&next));
            (Wish::Replace { settings }, lines)
        }
        Wish::Resume {} if !view.paused => return Ok(json!({"status":"unchanged"})),
        Wish::Resume {} => (Wish::Resume {}, vec!["Alles: pausiert → läuft".to_owned()]),
    };
    let call = Call::Preview {
        expected,
        change: wish.change(memory_days)?,
    };
    let (reply, start) = match exchange(session, home, grant, Some(sharing), call).await? {
        Ok(answer) => answer,
        Err(status) => return Ok(json!({"status":status})),
    };
    let Outcome::Review {
        review,
        review_until,
        relaxes,
        step_up,
        deletes,
    } = &reply.result
    else {
        return settled(&reply.result, false);
    };
    lines.extend(deletes.as_ref().map(deletion));
    let instance = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .key
        .instance_id
        .as_str()
        .to_owned();
    let mut end = reply.expires_at.min(*review_until);
    let answer = match step_up {
        Some(challenge) => {
            end = end.min(challenge.expires_at);
            // A text that the host did not commit to is never confirmed.
            let Some(answer) = confirmation(challenge, &instance) else {
                return Ok(json!({"status":"unavailable"}));
            };
            Some(answer)
        }
        None if *relaxes => return Ok(json!({"status":"unavailable"})),
        None => None,
    };
    let left = lease(session, &reply, end, start)?;
    let mut confirm = Confirm {
        sharing: reply.sharing_revision.to_string(),
        expected: expected.to_string(),
        change: wish,
        memory_days,
        review: review.clone(),
        review_until: review_until.to_string(),
        step_up: answer,
        handle: String::new(),
    };
    confirm.handle = proof(session, grant, &confirm)?;
    let text = step_up.as_ref().map(|challenge| challenge.text.as_str());
    let Some(summary) = summary(&instance, &lines, text, &confirm.handle) else {
        return Ok(json!({"status":"too_large"}));
    };
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: confirm.handle.clone(),
                summary,
            }],
        )
        .map_err(|()| Failure::Review)?;
    Ok(json!({
        "status":"review", "valid_ms":left.as_millis(), "lines":lines,
        // Null exactly for a change that allows nothing more.
        "step_up_text":text, "confirm":confirm,
    }))
}

/// Sends one confirmed change once.
async fn apply(
    session: &mut Session,
    home: &Path,
    code: Option<&str>,
    grant: NonZeroU64,
    confirm: &Confirm,
) -> Result<Value> {
    // An open message must be settled before a change.
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    if proof(session, grant, confirm)? != confirm.handle {
        return Err(Failure::Review);
    }
    let sharing = revision(&confirm.sharing)?;
    let call = confirm.call()?;
    validate(session, grant, sharing, &call)?;
    // An ended review must not use up the code.
    if confirm.until()? <= Timestamp::now() {
        return Ok(json!({"status":"expired"}));
    }
    session
        .binding
        .authorize(home, &confirm.handle, code.ok_or(Failure::Review)?)
        .map_err(|()| Failure::Review)?;
    match exchange(session, home, grant, Some(sharing), call).await? {
        Ok((reply, _)) => settled(&reply.result, false),
        Err(status) => Ok(json!({"status":status})),
    }
}

/// One request to the host. It is never repeated here. A status stands for an
/// answer that is missing.
async fn exchange(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> Result<std::result::Result<(Reply, Instant), &'static str>> {
    let writes = call.writes();
    let start = Instant::now();
    let reply: std::result::Result<Reply, SdkError> = session
        .client
        .policy_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await;
    let error = match reply {
        Ok(reply) => return Ok(Ok((reply, start))),
        Err(error) => error,
    };
    let reason = Failure::from(error);
    // A withdrawn grant still ends the view here. Another failure must not
    // hide that a change may have arrived.
    if matches!(reason, Failure::Denied | Failure::Unsupported)
        && let Err(lost) = session.refresh_permissions().await
        && (!writes || matches!(lost, Failure::Denied))
    {
        return Err(lost);
    }
    failed(writes, sharing.is_some(), reason).map(Err)
}

/// A wrong request must not use up the code.
fn validate(session: &Session, grant: NonZeroU64, sharing: NonZeroU64, call: &Call) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        sharing_revision: Some(sharing),
        action: call.clone(),
    }
    .validate()
    .map_err(|_| Failure::Invalid)
}

/// The answer to a change, and to anything the host refused. A stored change is
/// the truth even if its answer is late.
fn settled(result: &Outcome, pause: bool) -> Result<Value> {
    match result {
        Outcome::Applied { .. } if pause => Ok(json!({"status":"paused"})),
        Outcome::Applied { revision } => {
            Ok(json!({"status":"applied", "revision":revision.to_string()}))
        }
        // Only a stop is answered like this.
        Outcome::Unchanged => Ok(json!({"status":"already_paused"})),
        Outcome::Conflict => Ok(json!({"status":"conflict"})),
        Outcome::Protected => Ok(json!({"status":"protected"})),
        Outcome::View { .. } | Outcome::Review { .. } => Err(Failure::Changed),
    }
}

/// Null means unknown, or no limit in the member `limit`. It never becomes zero.
fn page(reply: &Reply, view: &View, left: Duration) -> Value {
    json!({
        "status":"view", "valid_ms":left.as_millis(), "writable":reply.writable,
        "instance":reply.instance.key.instance_id.as_str(),
        "sharing":reply.sharing_revision.to_string(),
        "expected":reply.policy_revision.map(|revision| revision.to_string()),
        "state":view.status, "paused":view.paused, "work_paused":view.work_paused,
        "settings":view.settings.as_ref().map(Wishes::new),
        "memory_days":view.settings.as_ref().and_then(|rules| rules.retention.memory_days),
        "background":view.background, "background_source":view.background_source,
        "usage":view.usage.iter().map(usage).collect::<Vec<_>>(),
        "time_zone":view.time_zone,
        "resets_at":view.resets_at.map(|time| time.to_string()),
    })
}

fn usage(row: &Usage) -> Value {
    let text = |value: Option<u64>| value.map(|value| value.to_string());
    json!({
        "resource":row.resource, "limit":text(row.limit), "limit_source":row.limit_source,
        "used":text(row.used), "reserved":text(row.reserved), "remaining":text(remaining(row)),
    })
}

/// A rest of unknown parts would be a guess.
fn remaining(row: &Usage) -> Option<u64> {
    Some(
        row.limit?
            .saturating_sub(row.used?.saturating_add(row.reserved?)),
    )
}

/// The time that remains for one answer.
fn lease(session: &Session, reply: &Reply, expires: Timestamp, start: Instant) -> Result<Duration> {
    let until = grant_deadline(start, reply.checked_at, expires)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(left)
}

/// The answer to a challenge which names exactly this action and assistant and
/// whose hash commits to the shown text.
fn confirmation(challenge: &StepUpChallenge, instance: &str) -> Option<StepUpConfirmParams> {
    let nonce: [u8; 32] = decode_hex(&challenge.nonce)?.try_into().ok()?;
    (challenge.action == STEP_UP_ACTION
        && challenge.target == instance
        && stepup_hash(&nonce, &challenge.text) == challenge.hash)
        .then(|| StepUpConfirmParams {
            stepup_id: challenge.stepup_id.clone(),
            hash: challenge.hash.clone(),
        })
}

/// Binds the confirmation to this login, selection, grant and the exact host
/// preview.
fn proof(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<String> {
    seal(&(&session.binding, &session.selected, grant), confirm)
}

fn seal(scope: &impl Serialize, confirm: &Confirm) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/policy/v1",
        scope,
        &confirm.sharing,
        &confirm.expected,
        &confirm.change,
        confirm.memory_days,
        &confirm.review,
        &confirm.review_until,
        &confirm.step_up,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// The whole effect in one line, so that the enrolled device never confirms a
/// browser that shows something else. None if it does not fit there.
fn summary(instance: &str, lines: &[String], text: Option<&str>, handle: &str) -> Option<String> {
    let mut parts = vec![format!("UIA {instance}")];
    parts.extend(lines.iter().cloned());
    // Its lines are joined like the ones above.
    parts.extend(text.map(|text| {
        let text = text.lines().collect::<Vec<_>>().join(" · ");
        format!("Lockert: {text}")
    }));
    parts.push(format!("Prüfsumme {handle}"));
    let summary = parts.join(" · ");
    (summary.len() <= MAX_SUMMARY_BYTES).then_some(summary)
}

/// The order of a list means nothing, so the same rows are no change.
fn settled_order(next: Settings, base: &Settings) -> Settings {
    fn rows<T: Clone + PartialEq>(next: Vec<T>, base: &[T]) -> Vec<T> {
        let same = next.len() == base.len()
            && next.iter().all(|row| base.contains(row))
            && base.iter().all(|row| next.contains(row));
        if same { base.to_vec() } else { next }
    }
    fn list<T: Clone + PartialEq>(next: Option<Vec<T>>, base: Option<&Vec<T>>) -> Option<Vec<T>> {
        next.map(|next| match base {
            Some(base) => rows(next, base),
            None => next,
        })
    }
    Settings {
        topics: list(next.topics, base.topics.as_ref()),
        sources: list(next.sources, base.sources.as_ref()),
        projects: list(next.projects, base.projects.as_ref()),
        sessions: list(next.sessions, base.sessions.as_ref()),
        quiet_notices: rows(next.quiet_notices, &base.quiet_notices),
        ..next
    }
}

/// One line for every changed field, also for the ones that allow less. The
/// host names only the others in its own text.
fn differences(base: &Settings, next: &Settings) -> Vec<String> {
    let mut lines = Vec::new();
    let mut row = |name: &str, old: String, new: String| {
        if old != new {
            lines.push(format!("{name}: {old} → {new}"));
        }
    };
    row(
        "Hintergrundarbeit",
        mode(base.background).into(),
        mode(next.background).into(),
    );
    row(
        "Vorlieben aus Gesprächen lernen",
        switch(base.memory_capture).into(),
        switch(next.memory_capture).into(),
    );
    row(
        "Wiederkehrende Recherche",
        research(base.research).into(),
        research(next.research).into(),
    );
    for ((resource, old), (_, new)) in limits(&base.budget).into_iter().zip(limits(&next.budget)) {
        row(name(resource), limit(resource, old), limit(resource, new));
    }
    let (old, new) = (&base.retention, &next.retention);
    row(
        "Beendete Recherchen behalten",
        days(old.research_days),
        days(new.research_days),
    );
    row(
        "Hinweise behalten",
        days(old.notice_days),
        days(new.notice_days),
    );
    let (old, new) = (base, next);
    list(&mut lines, "Themen", &old.topics, &new.topics);
    list(&mut lines, "Webquellen", &old.sources, &new.sources);
    list(&mut lines, "Projekte", &old.projects, &new.projects);
    list(&mut lines, "Sitzungen", &old.sessions, &new.sessions);
    let (old, new) = (kinds(&base.quiet_notices), kinds(&next.quiet_notices));
    if old != new {
        lines.push(format!("Hinweise ohne Meldung{}", moved(&old, &new)));
    }
    lines
}

fn list<T: PartialEq + Serialize>(
    lines: &mut Vec<String>,
    name: &str,
    old: &Option<Vec<T>>,
    new: &Option<Vec<T>>,
) {
    if old == new {
        return;
    }
    let (old, new) = (old.as_deref(), new.as_deref());
    let state = |rows: Option<&[T]>| match rows {
        None => "keine Einschränkung".to_owned(),
        Some([]) => "nichts erlaubt".to_owned(),
        Some(rows) => format!("{} erlaubt", rows.len()),
    };
    lines.push(format!(
        "{name}: {} → {}{}",
        state(old),
        state(new),
        moved(old.unwrap_or_default(), new.unwrap_or_default())
    ));
}

/// JSON quotes each name, so none can look like two or like another line.
fn moved<T: PartialEq + Serialize>(old: &[T], new: &[T]) -> String {
    let only = |label: &str, rows: &[T], other: &[T]| {
        let rows: Vec<_> = rows.iter().filter(|row| !other.contains(row)).collect();
        if rows.is_empty() {
            return String::new();
        }
        let names = serde_json::to_string(&rows).unwrap_or_default();
        format!("; {label} {names}")
    };
    format!("{}{}", only("neu", new, old), only("entfernt", old, new))
}

/// A count that was not made is no zero.
fn deletion(deletes: &Deletion) -> String {
    let count = |rows: Option<u32>| match rows {
        Some(rows) => rows.to_string(),
        None => "nicht gezählt".into(),
    };
    format!(
        "Das nächste Aufräumen löscht: Recherchen {}, Hinweise {}, Erinnerungen {}",
        count(deletes.research),
        count(deletes.notices),
        count(deletes.memories)
    )
}

const fn mode(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "aus",
        Mode::Observe => "nur Prüfungen und Gesprächsanstöße",
        Mode::ApprovedWork => "auch freigegebene Aufträge",
    }
}

const fn switch(on: bool) -> &'static str {
    if on { "an" } else { "aus" }
}

const fn research(research: Research) -> &'static str {
    match research {
        Research::SuggestOnly => "nur vorschlagen",
        Research::Authorized => "erlaubt",
    }
}

fn limits(budget: &Budget) -> [(Resource, Option<u64>); 7] {
    [
        (Resource::ModelCalls, budget.model_calls.map(u64::from)),
        (Resource::Tokens, budget.tokens),
        (Resource::CostMicroUsd, budget.cost_micro_usd),
        (Resource::WallSeconds, budget.wall_seconds),
        (Resource::WebRequests, budget.web_requests.map(u64::from)),
        (Resource::Wakes, budget.wakes.map(u64::from)),
        (Resource::Concurrent, budget.concurrent.map(u64::from)),
    ]
}

const fn name(resource: Resource) -> &'static str {
    match resource {
        Resource::ModelCalls => "Modellaufrufe pro Tag",
        Resource::Tokens => "Token pro Tag",
        Resource::CostMicroUsd => "Kosten pro Tag",
        Resource::WallSeconds => "Laufzeit pro Tag",
        Resource::WebRequests => "Webabrufe pro Tag",
        Resource::Wakes => "Automatische Starts pro Tag",
        Resource::Concurrent => "Gleichzeitige Arbeiten",
    }
}

fn limit(resource: Resource, value: Option<u64>) -> String {
    match (value, resource) {
        (None, _) => "keine eigene Grenze".into(),
        (Some(micro), Resource::CostMicroUsd) => {
            format!("{},{:06} US-Dollar", micro / 1_000_000, micro % 1_000_000)
        }
        (Some(seconds), Resource::WallSeconds) => format!("{seconds} Sekunden"),
        (Some(value), _) => value.to_string(),
    }
}

fn days(days: Option<u16>) -> String {
    days.map_or_else(|| "bis zum Löschen".into(), |days| format!("{days} Tage"))
}

fn kinds(kinds: &[Kind]) -> Vec<&'static str> {
    kinds
        .iter()
        .map(|kind| match kind {
            Kind::Reminder => "Erinnerung",
            Kind::Research => "Recherche",
            Kind::Outreach => "Nachricht",
            Kind::Watch => "Beobachtung",
            Kind::Briefing => "Überblick",
            Kind::Proposal => "Vorschlag",
            Kind::Work => "Arbeit",
            Kind::Approval => "Freigabe",
            Kind::Security => "Sicherheit",
        })
        .collect()
}

/// A missing release must neither end the login nor close the conversation, and
/// a change without an answer may have taken effect. The host refuses a further
/// step when its release has changed.
fn failed(writes: bool, continues: bool, reason: Failure) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if continues => Ok("conflict"),
        Failure::Denied => Ok("not_released"),
        Failure::Unsupported | Failure::Invalid => Ok("unavailable"),
        _ => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn parse(value: Value) -> Result<Operation> {
        serde_json::from_value(value).map_err(|_| Failure::Invalid)
    }

    fn wishes() -> Value {
        json!({
            "background":"observe", "memory_capture":true, "research":"suggest_only",
            "topics":["Garden", "Music"], "sources":null, "projects":null, "sessions":[],
            "budget":{
                "model_calls":null, "tokens":"0", "cost_micro_usd":"18446744073709551615",
                "wall_seconds":null, "web_requests":null, "wakes":null, "concurrent":null,
            },
            "research_days":null, "notice_days":7, "quiet_notices":["research"],
        })
    }

    fn replace(settings: Value) -> Value {
        json!({"kind":"replace", "settings":settings})
    }

    fn settings() -> std::result::Result<Settings, String> {
        let wishes: Wishes = serde_json::from_value(wishes()).map_err(|error| error.to_string())?;
        wishes.settings(Some(30)).map_err(|_| "settings".into())
    }

    fn confirm() -> Value {
        json!({
            "sharing":"7", "expected":"4", "change":replace(wishes()), "memory_days":30,
            "review":"ab".repeat(32), "review_until":"2026-05-01T10:00:00Z",
            "step_up":{"stepup_id":"ab".repeat(16), "hash":"cd".repeat(32)},
            "handle":"ef".repeat(32),
        })
    }

    #[test]
    fn only_known_operations_and_complete_wishes_are_accepted() {
        let preview =
            |change: Value| json!({"op":"preview","sharing":"7","expected":"0","change":change});
        for known in [
            json!({"op":"open"}),
            json!({"op":"pause","sharing":"7"}),
            preview(replace(wishes())),
            preview(json!({"kind":"resume"})),
            json!({"op":"apply","confirm":confirm()}),
        ] {
            assert!(parse(known.clone()).is_ok(), "{known}");
        }
        let changed = |member: &str, value: Option<Value>| {
            let mut settings = wishes();
            match value {
                Some(value) => settings[member] = value,
                None => {
                    if let Some(all) = settings.as_object_mut() {
                        all.remove(member);
                    }
                }
            }
            preview(replace(settings))
        };
        for unknown in [
            json!({"op":"open","all":true}),
            json!({"op":"pause"}),
            json!({"op":"reset"}),
            preview(json!({"kind":"resume","settings":wishes()})),
            changed("memory_days", Some(json!(30))),
            // A forgotten list must never lift a restriction.
            changed("topics", None),
            changed("notice_days", None),
            changed("budget", Some(json!({"tokens":"5"}))),
            json!({"op":"preview","sharing":7,"expected":"0","change":{"kind":"resume"}}),
            Value::Null,
        ] {
            assert!(parse(unknown.clone()).is_err(), "{unknown}");
        }
    }

    #[test]
    fn every_nullable_setting_must_be_present_and_null_stays_null() -> TestResult {
        let change = |settings: &Value| {
            parse(json!({
                "op":"preview", "sharing":"7", "expected":"0", "change":replace(settings.clone()),
            }))
        };
        let lists = [
            "topics",
            "sources",
            "projects",
            "sessions",
            "research_days",
            "notice_days",
        ];
        let amounts = [
            "model_calls",
            "tokens",
            "cost_micro_usd",
            "wall_seconds",
            "web_requests",
            "wakes",
            "concurrent",
        ];
        for (parent, members) in [("", &lists[..]), ("/budget", &amounts[..])] {
            for member in members {
                let mut value = wishes();
                value.pointer_mut(parent).ok_or("parent")?[*member] = Value::Null;
                assert!(change(&value).is_ok(), "{member}");
                let read: Wishes = serde_json::from_value(value.clone())?;
                assert_eq!(serde_json::to_value(read)?, value, "{member}");
                value
                    .pointer_mut(parent)
                    .and_then(Value::as_object_mut)
                    .ok_or("parent")?
                    .remove(*member);
                assert!(change(&value).is_err(), "{member}");
            }
        }
        Ok(())
    }

    #[test]
    fn an_amount_is_exact_decimal_text_in_its_range() {
        assert!(matches!(amount::<u16>(Some("65535")), Ok(Some(65535))));
        assert!(matches!(amount::<u64>(None), Ok(None)));
        for wrong in ["", "00", "+1", " 1", "1.0", "-1", "65536"] {
            assert!(amount::<u16>(Some(wrong)).is_err(), "{wrong}");
        }
        assert!(matches!(number("0"), Ok(0)));
        assert!(number(&u64::MAX.to_string()).is_err());
        assert!(revision("0").is_err());
    }

    #[test]
    fn only_the_confirmation_needs_the_enrolled_device() {
        assert!((SLOT.needs_device)(&json!({"op":"apply"})));
        for op in ["open", "pause", "preview"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
    }

    #[test]
    fn the_hidden_age_limit_travels_along_and_none_stays_apart_from_empty() -> TestResult {
        let base = settings()?;
        assert_eq!(base.retention.memory_days, Some(30));
        assert!(base.topics.is_some() && base.sources.is_none());
        assert_eq!(base.sessions.as_deref(), Some(&[][..]));
        assert_eq!(serde_json::to_value(Wishes::new(&base))?, wishes());
        let Ok(call) = serde_json::from_value::<Confirm>(confirm())?.call() else {
            return Err("call".into());
        };
        let call = serde_json::to_value(call)?;
        assert_eq!(call["change"]["settings"]["retention"]["memory_days"], 30);
        Ok(())
    }

    #[test]
    fn every_changed_field_has_its_line_and_order_is_no_change() -> TestResult {
        let base = settings()?;
        let mut same = base.clone();
        same.topics = Some(vec!["Music".into(), "Garden".into()]);
        assert!(settled_order(same, &base) == base);
        let mut next = base.clone();
        next.topics = Some(vec!["Music".into()]);
        next.sessions = None;
        next.budget.tokens = None;
        next.budget.cost_micro_usd = Some(1_250_000);
        next.quiet_notices.clear();
        let lines = differences(&base, &next);
        assert_eq!(lines.len(), 5);
        for part in [
            "Token pro Tag: 0 → keine eigene Grenze",
            "→ 1,250000 US-Dollar",
            "Themen: 2 erlaubt → 1 erlaubt; entfernt [\"Garden\"]",
            "Sitzungen: nichts erlaubt → keine Einschränkung",
            "Hinweise ohne Meldung; entfernt [\"Recherche\"]",
        ] {
            assert!(lines.iter().any(|line| line.contains(part)), "{part}");
        }
        let text = summary("mira-1", &lines, Some("a\nb"), "seal").ok_or("summary")?;
        assert!(text.starts_with("UIA mira-1") && text.ends_with("Prüfsumme seal"));
        assert!(text.contains("Lockert: a · b") && !text.contains('\n'));
        let long = ["x".repeat(MAX_SUMMARY_BYTES)];
        assert!(summary("mira-1", &long, None, "seal").is_none());
        Ok(())
    }

    #[test]
    fn a_step_up_must_fit_its_text_action_and_assistant() -> TestResult {
        let challenge = |action: &str, target: &str, text: &str| -> TestChallenge {
            Ok(StepUpChallenge {
                stepup_id: "ab".repeat(16),
                action: action.into(),
                target: target.into(),
                text: text.into(),
                nonce: "cd".repeat(32),
                hash: stepup_hash(&[0xcd; 32], "text"),
                expires_at: "2026-05-01T10:00:00Z".parse()?,
            })
        };
        assert!(confirmation(&challenge(STEP_UP_ACTION, "one", "text")?, "one").is_some());
        assert!(confirmation(&challenge(STEP_UP_ACTION, "one", "text.")?, "one").is_none());
        assert!(confirmation(&challenge(STEP_UP_ACTION, "two", "text")?, "one").is_none());
        assert!(confirmation(&challenge("models.set", "one", "text")?, "one").is_none());
        let mut nonce = challenge(STEP_UP_ACTION, "one", "text")?;
        nonce.nonce = "cd".repeat(31);
        assert!(confirmation(&nonce, "one").is_none());
        Ok(())
    }

    type TestChallenge = std::result::Result<StepUpChallenge, jiff::Error>;

    #[test]
    fn the_proof_covers_every_member_of_the_confirmation() -> TestResult {
        let sealed = |value: Value, scope: &str| -> std::result::Result<String, String> {
            let confirm: Confirm =
                serde_json::from_value(value).map_err(|error| error.to_string())?;
            seal(&scope, &confirm).map_err(|_| "seal".to_owned())
        };
        let original = sealed(confirm(), "login")?;
        assert_eq!(original, sealed(confirm(), "login")?);
        assert_ne!(original, sealed(confirm(), "other")?);
        for (member, other) in [
            ("sharing", json!("8")),
            ("expected", json!("5")),
            ("change", json!({"kind":"resume"})),
            ("memory_days", Value::Null),
            ("review", json!("ef".repeat(32))),
            ("review_until", json!("2026-05-01T10:00:01Z")),
            ("step_up", Value::Null),
        ] {
            let mut changed = confirm();
            changed[member] = other;
            assert_ne!(original, sealed(changed, "login")?, "{member}");
        }
        Ok(())
    }

    #[test]
    fn a_rest_needs_every_part_and_never_falls_below_zero() {
        let row = |limit, used, reserved| {
            remaining(&Usage {
                resource: Resource::Tokens,
                limit,
                limit_source: None,
                used,
                reserved,
            })
        };
        assert_eq!(row(Some(10), Some(4), Some(3)), Some(3));
        assert_eq!(row(Some(10), Some(u64::MAX), Some(3)), Some(0));
        assert_eq!(row(None, Some(4), Some(3)), None);
        assert_eq!(row(Some(10), None, Some(3)), None);
        assert_eq!(row(Some(10), Some(4), None), None);
    }

    #[test]
    fn a_lost_change_is_uncertain_and_a_missing_release_only_a_status() {
        for reason in [Failure::Offline, Failure::Denied, Failure::Unsupported] {
            assert!(matches!(failed(true, true, reason), Ok("uncertain")));
        }
        let read = |continues| failed(false, continues, Failure::Denied);
        assert!(matches!(read(false), Ok("not_released")));
        assert!(matches!(read(true), Ok("conflict")));
        assert!(matches!(
            failed(false, false, Failure::Unsupported),
            Ok("unavailable")
        ));
        assert!(matches!(
            failed(false, false, Failure::Restart),
            Err(Failure::Restart)
        ));
    }
}
