//! Limits and models of the conversation. Nothing is kept here: every answer
//! carries what the next step repeats. A change needs a preview of the host
//! and a fresh code from the enrolled device. A change without an answer stays
//! uncertain. Only the owner can send exactly the same change again. The
//! limits themselves are changed in the policy.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantChatBudget as Budget, AssistantChatBudgetRow as BudgetRow,
    AssistantChatDisclosure as Disclosure, AssistantChatRoute as Route,
    AssistantChatSettingsAction as Call, AssistantChatSettingsChange as Change,
    AssistantChatSettingsReply as Reply, AssistantChatSettingsRequest as Request,
    AssistantChatSettingsResult as Outcome, AssistantChatToolClass, AssistantModelChoice,
    AssistantTurnPurpose, AssistantTurnRestriction, RemoteCallErrorKind, SdkError,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing, token,
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device: |operation| operation["op"] == "apply",
    run,
};

const LEASE: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Show {},
    Preview {
        expected: String,
        change: Change,
    },
    Apply {
        confirm: Confirm,
    },
    /// Offers the same review to the enrolled device again. A used code has
    /// withdrawn it there. Nothing is sent to the host.
    Renew {
        confirm: Confirm,
    },
}

/// Everything that the confirmation repeats. The browser returns it unchanged,
/// so another attempt sends the same content under the same request ID.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    expected: String,
    change: Change,
    review: String,
    review_until: String,
    request_id: String,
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
            change: self.change.clone(),
            review: self.review.clone(),
            review_until: self.until()?,
            request_id: self.request_id.clone(),
        })
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before. Zero means never changed.
fn number(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| *number < u64::MAX && number.to_string() == text)
        .ok_or(Failure::Invalid)
}

/// The host admits this path through the conversation rights. Whether the
/// device may also write is reported only in the answer.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [
            Capability::Discover,
            Capability::ReadConversation,
            Capability::SendMessage,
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
    let (call, change, confirm) = match operation {
        Operation::Show {} => (Call::InspectAll {}, None, None),
        Operation::Preview { expected, change } => {
            let call = Call::Preview {
                expected: number(&expected)?,
                change: change.clone(),
            };
            (call, Some(change), None)
        }
        Operation::Apply { confirm } => (confirm.call()?, None, Some(confirm)),
        Operation::Renew { confirm } => return renew(session, home, grant, &confirm),
    };
    validate(session, grant, &call)?;
    if let Some(confirm) = &confirm {
        // An open message must be settled before a change.
        if session.chat.pending() {
            return Err(Failure::Unknown);
        }
        if proof(session, grant, confirm)? != confirm.handle {
            return Err(Failure::Review);
        }
        // An ended review must not use up the code.
        if confirm.until()? <= Timestamp::now() {
            return Ok(json!({"status":"expired"}));
        }
        session
            .binding
            .authorize(
                home,
                &confirm.handle,
                access.code.as_deref().ok_or(Failure::Review)?,
            )
            .map_err(|()| Failure::Review)?;
    }
    let shows = matches!(call, Call::InspectAll {});
    let writes = call.writes();
    let previews = change.is_some();
    let start = Instant::now();
    let mut answer = exchange(session, home, grant, call).await;
    // An older host refuses the form that names every tool class. Neither read
    // changes anything there.
    if shows
        && matches!(
            answer,
            Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
        )
    {
        answer = exchange(session, home, grant, Call::Inspect {}).await;
    }
    let reply = match answer {
        Ok(reply) => reply,
        Err(error) => {
            let reason = Failure::from(error);
            // A withdrawn grant still ends the view here. Another failure must
            // not hide that a change may have arrived.
            if matches!(reason, Failure::Denied | Failure::Unsupported)
                && let Err(lost) = session.refresh_permissions().await
                && (!writes || matches!(lost, Failure::Denied))
            {
                return Err(lost);
            }
            return failed(writes, previews, reason).map(|status| json!({"status":status}));
        }
    };
    match &reply.result {
        Outcome::View { .. } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            view(&reply, left).ok_or(Failure::Changed)
        }
        Outcome::Review {
            review,
            review_until,
            invalidates,
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let mut confirm = Confirm {
                expected: reply.settings_revision.to_string(),
                change: change.ok_or(Failure::Changed)?,
                review: review.clone(),
                review_until: review_until.to_string(),
                // Made once for this review and never again.
                request_id: token()?,
                handle: String::new(),
            };
            confirm.handle = proof(session, grant, &confirm)?;
            offer(session, home, &confirm)?;
            Ok(json!({
                "status":"review", "valid_ms":left.as_millis(),
                "invalidates":invalidates, "confirm":confirm,
            }))
        }
        // The change is stored, so a late answer is still the truth.
        Outcome::Applied {
            revision,
            receipt,
            replayed,
        } => Ok(json!({
            "status":"applied", "revision":revision.to_string(), "receipt":receipt,
            "replayed":replayed,
        })),
        Outcome::Refused { reason } => Ok(json!({"status":"refused", "reason":reason})),
        Outcome::Unchanged {} => Ok(json!({"status":"unchanged"})),
        Outcome::Protected {} => Ok(json!({"status":"protected"})),
        Outcome::Conflict {} => Ok(json!({"status":"conflict"})),
    }
}

/// One exchange. It is never repeated here.
async fn exchange(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    call: Call,
) -> std::result::Result<Reply, SdkError> {
    session
        .client
        .chat_settings_if_current(&session.selection, grant, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
}

/// A wrong request must not look like a missing function.
fn validate(session: &Session, grant: NonZeroU64, call: &Call) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        action: call.clone(),
    }
    .validate()
    .map_err(|_| Failure::Invalid)
}

fn view(reply: &Reply, left: Duration) -> Option<Value> {
    let Outcome::View {
        default_purpose,
        restriction,
        working_context,
        worker,
        reflection,
        choices,
        disclosures,
        budget,
        tools,
    } = &reply.result
    else {
        return None;
    };
    Some(json!({
        "status":"view", "valid_ms":left.as_millis(), "writable":reply.writable,
        "revision":reply.settings_revision.to_string(),
        // Null means that the owner has set nothing.
        "default_purpose":default_purpose, "restriction":restriction,
        "working_context":working_context,
        "worker":route(worker), "reflection":route(reflection),
        "choices":choices.iter().map(model).collect::<Vec<_>>(),
        "disclosures":disclosures.iter().map(disclosure).collect::<Vec<_>>(),
        "budget":budget.as_deref().map(limits),
        // Null means that the host reports no tools.
        "tools":tools,
    }))
}

fn model(choice: &AssistantModelChoice) -> Value {
    json!({"provider":choice.provider, "model":choice.model, "effort":choice.effort})
}

/// Null means that this work follows the assistant.
fn route(route: &Route) -> Option<Value> {
    match route {
        Route::FollowAssistant {} => None,
        Route::Model { choice } => Some(model(choice)),
    }
}

fn disclosure(row: &Disclosure) -> Value {
    json!({
        "kind":row.kind, "reference":row.reference, "purposes":row.purposes,
        "route":row.route.as_ref().map(model),
        "granted_at":row.granted_at.map(|time| time.to_string()),
        // Null means until it is revoked.
        "expires_at":row.expires_at.map(|time| time.to_string()),
        "current":row.current,
    })
}

fn limits(budget: &Budget) -> Value {
    json!({
        "resets_at":budget.resets_at.map(|time| time.to_string()),
        "currency":budget.currency,
        "rows":budget.rows.iter().map(limit).collect::<Vec<_>>(),
    })
}

/// Null means no limit in the first and unknown in the other members. It never
/// becomes zero.
fn limit(row: &BudgetRow) -> Value {
    let text = |value: Option<u64>| value.map(|value| value.to_string());
    json!({
        "resource":row.resource, "limit":text(row.limit), "used":text(row.used),
        "reserved":text(row.reserved), "remaining":text(row.remaining),
    })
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

/// The time that remains for a review which the host made earlier.
fn remaining(until: Timestamp, now: Timestamp) -> Option<Duration> {
    Duration::try_from(until.duration_since(now))
        .ok()
        .filter(|left| !left.is_zero())
        .map(|left| left.min(LEASE))
}

fn renew(session: &Session, home: &Path, grant: NonZeroU64, confirm: &Confirm) -> Result<Value> {
    if proof(session, grant, confirm)? != confirm.handle {
        return Err(Failure::Review);
    }
    let Some(left) = remaining(confirm.until()?, Timestamp::now()) else {
        return Ok(json!({"status":"expired"}));
    };
    offer(session, home, confirm)?;
    Ok(json!({"status":"renewed", "valid_ms":left.as_millis(), "confirm":confirm}))
}

/// Binds the confirmation to this login, selection, grant and the exact host
/// preview with its request ID.
fn proof(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<String> {
    seal(&(&session.binding, &session.selected, grant), confirm)
}

fn seal(scope: &impl Serialize, confirm: &Confirm) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/chat-settings/v1",
        scope,
        &confirm.expected,
        &confirm.change,
        &confirm.review,
        &confirm.review_until,
        &confirm.request_id,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// Show the change on the enrolled device, which gives the code for it.
fn offer(session: &Session, home: &Path, confirm: &Confirm) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: confirm.handle.clone(),
                summary: summary(label.instance.key.instance_id.as_str(), confirm),
            }],
        )
        .map_err(|()| Failure::Review)
}

/// The whole effect, so that the enrolled device never confirms a browser that
/// shows something else.
fn summary(instance: &str, confirm: &Confirm) -> String {
    let change = match &confirm.change {
        Change::DefaultPurpose { purpose } => {
            format!("Standardzweck: {}", purpose_name(*purpose))
        }
        Change::Restriction { restriction } => {
            format!("Einschränkung: {}", restriction_name(*restriction))
        }
        Change::WorkingContext { enabled } => {
            format!("Arbeitskontext: {}", if *enabled { "an" } else { "aus" })
        }
        Change::Tool { class, enabled } => format!(
            "Werkzeug im Gespräch, {}: {}",
            tool_name(*class),
            if *enabled { "an" } else { "aus" }
        ),
        Change::WorkerRoute { route } => {
            format!(
                "Modell für neu freigegebene Aufträge: {}",
                route_name(route)
            )
        }
        Change::ReflectionRoute { route } => {
            format!("Modell für Reflexion: {}", route_name(route))
        }
        Change::RevokeDisclosure { reference } => format!("Freigabe widerrufen: {reference}"),
    };
    format!("UIA {instance} · {change} · Prüfsumme {}", confirm.handle)
}

fn tool_name(class: AssistantChatToolClass) -> &'static str {
    use AssistantChatToolClass as T;
    match class {
        T::Status => "eigene Arbeit ansehen",
        T::Sessions => "Sitzungen ansehen",
        T::Web => "Webseiten lesen",
        T::Work => "Hintergrundarbeit starten",
        T::Proposals => "Vorschläge machen",
        T::HostFiles => "mit Dateien auf deinen Rechnern arbeiten",
        T::HostCommands => "feste Befehle auf deinen Rechnern ausführen",
    }
}

fn route_name(route: &Route) -> String {
    match route {
        Route::FollowAssistant {} => "wie die UIA".into(),
        Route::Model { choice } => {
            let mut name = format!("{} / {}", choice.provider, choice.model);
            if let Some(effort) = &choice.effort {
                name.push_str(" / ");
                name.push_str(effort);
            }
            name
        }
    }
}

fn purpose_name(purpose: Option<AssistantTurnPurpose>) -> &'static str {
    use AssistantTurnPurpose as P;
    match purpose {
        None => "automatisch",
        Some(P::Converse) => "Gespräch",
        Some(P::Explain) => "Erklären",
        Some(P::ExploreIdea) => "Idee weiterdenken",
        Some(P::Draft) => "Entwurf schreiben",
        Some(P::Plan) => "Plan erstellen",
        // The host does not accept these as a default.
        Some(
            P::Research | P::Recall | P::Execute | P::FollowUp | P::Reflect | P::Report | P::Setup,
        ) => "anderer Zweck",
    }
}

fn restriction_name(restriction: Option<AssistantTurnRestriction>) -> &'static str {
    use AssistantTurnRestriction as R;
    match restriction {
        None => "keine",
        Some(R::ReadOnly) => "nur lesen",
        Some(R::NoTools) => "keine Werkzeuge",
        Some(R::DiscussOnly) => "nur besprechen",
    }
}

/// A missing function must neither end the login nor close the conversation,
/// and a change without an answer may have taken effect. The host refuses a
/// preview when its state has changed.
fn failed(writes: bool, previews: bool, reason: Failure) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if previews => Ok("conflict"),
        Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok("unavailable"),
        _ => Err(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    const UNTIL: &str = "2026-05-01T10:00:00.123456789Z";

    fn parse(value: Value) -> Result<Operation> {
        serde_json::from_value(value).map_err(|_| Failure::Invalid)
    }

    fn worker(model: &str) -> Value {
        json!({"kind":"worker_route","route":{
            "kind":"model","choice":{"provider":"p","model":model},
        }})
    }

    fn confirm() -> Value {
        json!({
            "expected":"4", "change":worker("a"), "review":"ab".repeat(32),
            "review_until":UNTIL, "request_id":"request-1", "handle":"cd".repeat(32),
        })
    }

    #[test]
    fn only_known_operations_and_members_are_accepted() {
        for known in [
            json!({"op":"show"}),
            json!({"op":"preview","expected":"0","change":worker("a")}),
            json!({"op":"preview","expected":"0","change":{"kind":"default_purpose"}}),
            json!({"op":"preview","expected":"0","change":{
                "kind":"reflection_route","route":{"kind":"follow_assistant"},
            }}),
            json!({"op":"preview","expected":"3","change":{
                "kind":"revoke_disclosure","reference":"ab".repeat(32),
            }}),
            json!({"op":"apply","confirm":confirm()}),
            json!({"op":"renew","confirm":confirm()}),
        ] {
            assert!(parse(known.clone()).is_ok(), "{known}");
        }
        let mut wider = confirm();
        wider["writable"] = json!(true);
        for unknown in [
            json!({"op":"show","all":true}),
            json!({"op":"budget","tokens":"5"}),
            json!({"op":"preview","expected":3,"change":worker("a")}),
            json!({"op":"preview","expected":"3","change":{"kind":"budget","tokens":5}}),
            json!({"op":"preview","expected":"3","change":{
                "kind":"working_context","enabled":true,"grant":true,
            }}),
            json!({"op":"apply","confirm":wider}),
            json!({"op":"apply"}),
            Value::Null,
        ] {
            assert!(parse(unknown.clone()).is_err(), "{unknown}");
        }
    }

    #[test]
    fn a_revision_is_exact_decimal_text() {
        assert!(matches!(number("0"), Ok(0)));
        for wrong in ["", "00", "+1", " 1", "1.0", "-1", &u64::MAX.to_string()] {
            assert!(matches!(number(wrong), Err(Failure::Invalid)), "{wrong}");
        }
    }

    #[test]
    fn only_the_confirmation_needs_the_enrolled_device() {
        assert!((SLOT.needs_device)(&json!({"op":"apply"})));
        for op in ["show", "preview", "renew"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
    }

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
            ("expected", json!("5")),
            ("change", worker("b")),
            ("review", json!("ef".repeat(32))),
            ("review_until", json!("2026-05-01T10:00:01Z")),
            ("request_id", json!("request-2")),
        ] {
            let mut changed = confirm();
            changed[member] = other;
            assert_ne!(original, sealed(changed, "login")?, "{member}");
        }
        Ok(())
    }

    #[test]
    fn another_attempt_sends_the_same_request_until_the_review_ends() -> TestResult {
        let first: Confirm = serde_json::from_value(confirm())?;
        // The page returns what it received.
        let second: Confirm = serde_json::from_value(serde_json::to_value(&first)?)?;
        let (Ok(one), Ok(two)) = (first.call(), second.call()) else {
            return Err("call".into());
        };
        assert!(one == two);
        assert_eq!(
            serde_json::to_value(&one)?["request_id"],
            json!("request-1")
        );
        let until: Timestamp = UNTIL.parse()?;
        let before = until.checked_sub(jiff::SignedDuration::from_secs(30))?;
        assert_eq!(remaining(until, before), Some(Duration::from_secs(30)));
        assert_eq!(remaining(until, until), None);
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            let mut changed = confirm();
            changed["review_until"] = json!(wrong);
            let changed: Confirm = serde_json::from_value(changed)?;
            assert!(matches!(changed.call(), Err(Failure::Invalid)));
        }
        Ok(())
    }

    #[test]
    fn the_device_sees_the_exact_model() -> TestResult {
        let confirm: Confirm = serde_json::from_value(confirm())?;
        let text = summary("mira-1", &confirm);
        for part in ["mira-1", "neu freigegebene Aufträge", "p / a"] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.ends_with(&confirm.handle));
        Ok(())
    }

    #[test]
    fn a_lost_change_is_uncertain_and_a_missing_function_only_a_status() {
        for reason in [Failure::Offline, Failure::Denied, Failure::Unsupported] {
            assert!(matches!(failed(true, false, reason), Ok("uncertain")));
        }
        assert!(matches!(
            failed(false, true, Failure::Denied),
            Ok("conflict")
        ));
        assert!(matches!(
            failed(false, false, Failure::Unsupported),
            Ok("unavailable")
        ));
        assert!(matches!(
            failed(false, false, Failure::Offline),
            Err(Failure::Offline)
        ));
    }

    #[test]
    fn unknown_use_stays_null_and_large_numbers_stay_exact() -> TestResult {
        let row: BudgetRow = serde_json::from_value(json!({
            "resource":"cost","limit":u64::MAX,
        }))?;
        let row = limit(&row);
        assert_eq!(row["limit"], json!(u64::MAX.to_string()));
        for member in ["used", "reserved", "remaining"] {
            assert_eq!(row.get(member), Some(&Value::Null), "{member}");
        }
        Ok(())
    }
}
