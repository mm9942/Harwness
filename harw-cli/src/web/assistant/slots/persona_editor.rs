//! Identity and personality of the assistant. Nothing is kept here: every
//! answer carries what the next step repeats. A change needs a preview of the
//! host and a fresh code from the enrolled device. A change without an answer
//! stays uncertain. Only the owner can send exactly the same change again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantLearnedField as LearnedField, AssistantPersonaChange as Change,
    AssistantPersonaDifference as Difference, AssistantPersonaEditorAction as Call,
    AssistantPersonaEditorReply as Reply, AssistantPersonaEditorRequest as Request,
    AssistantPersonaEditorResult as Outcome, AssistantPersonaField as Field,
    AssistantPersonaFieldEdit as FieldEdit, AssistantPersonaFieldRow as Row,
    AssistantPersonaHistoryRow as HistoryRow,
    AssistantPersonaLearnedDifference as LearnedDifference, AssistantPersonaLearning as Learning,
    AssistantPersonaLearningMode as LearningMode, SdkError,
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
    Learning {},
    History {
        before: Option<String>,
    },
    Preview {
        expected: String,
        change: Wish,
    },
    Apply {
        confirm: Confirm,
    },
    /// Offers the same review to the enrolled device again. A used code has
    /// withdrawn it there. Nothing is sent to the host.
    Renew {
        confirm: Confirm,
    },
    Export {},
}

/// A change in the words of the browser. A revision is exact decimal text.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Edit {
        fields: Vec<FieldEdit>,
    },
    Restore {
        revision: String,
    },
    ImportToml {
        text: String,
    },
    ImportMarkdown {
        identity: Option<String>,
        personality: Option<String>,
        user: Option<String>,
    },
    /// The rule for learning. Null follows the installed definition again.
    Learning {
        choice: Option<Learning>,
    },
}

/// Everything that the confirmation repeats. The browser returns it unchanged,
/// so another attempt sends the same content under the same request ID.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    expected: String,
    change: Wish,
    review: String,
    review_until: String,
    request_id: String,
    share_name: bool,
    /// The fields that the host has previewed. Every summary on the enrolled
    /// device names them, because an import or a restore does not.
    fields: Vec<Field>,
    handle: String,
}

impl Wish {
    /// The host reads documents with LF only.
    fn normalized(self) -> Self {
        let lf = |text: String| text.replace("\r\n", "\n");
        match self {
            Self::ImportToml { text } => Self::ImportToml { text: lf(text) },
            Self::ImportMarkdown {
                identity,
                personality,
                user,
            } => Self::ImportMarkdown {
                identity: identity.map(lf),
                personality: personality.map(lf),
                user: user.map(lf),
            },
            other => other,
        }
    }

    fn change(&self) -> Result<Change> {
        Ok(match self.clone() {
            Self::Edit { fields } => Change::Edit { fields },
            Self::Restore { revision } => Change::Restore {
                revision: number(&revision)?,
            },
            Self::ImportToml { text } => Change::ImportToml { text },
            Self::ImportMarkdown {
                identity,
                personality,
                user,
            } => Change::ImportMarkdown {
                identity,
                personality,
                user,
            },
            Self::Learning { choice } => Change::Learning { choice },
        })
    }

    /// Shown on the enrolled device, without any value.
    fn summary(&self) -> String {
        match self {
            Self::Edit { .. } => "Persönlichkeit: Änderung".into(),
            Self::Restore { revision } => {
                format!("Persönlichkeit: Wiederherstellung von Revision {revision}")
            }
            Self::ImportToml { .. } | Self::ImportMarkdown { .. } => {
                "Persönlichkeit: Import".into()
            }
            Self::Learning { choice } => {
                format!("Persönlichkeit: Lernregel {}", rule_name(choice.as_ref()))
            }
        }
    }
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
            change: self.change.change()?,
            review: self.review.clone(),
            review_until: self.until()?,
            request_id: self.request_id.clone(),
            share_name: self.share_name,
        })
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before. The installed persona is zero.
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
    let (call, wish, confirm) = match operation {
        Operation::Show {} => (Call::Show {}, None, None),
        Operation::Learning {} => (Call::ShowLearning {}, None, None),
        Operation::Export {} => (Call::Export {}, None, None),
        Operation::History { before } => {
            let before = before.as_deref().map(number).transpose()?;
            (Call::History { before }, None, None)
        }
        Operation::Preview { expected, change } => {
            let wish = change.normalized();
            let call = Call::Preview {
                expected: number(&expected)?,
                change: wish.change()?,
            };
            (call, Some(wish), None)
        }
        Operation::Apply { confirm } => (confirm.call()?, None, Some(confirm)),
        Operation::Renew { confirm } => return renew(session, home, grant, &confirm),
    };
    if !valid(session, grant, &call)? {
        return Ok(json!({"status":"invalid"}));
    }
    if let Some(confirm) = &confirm {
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
    let writes = call.writes();
    let continues = matches!(
        call,
        Call::History { before: Some(_) } | Call::Preview { .. }
    );
    let missing = if matches!(call, Call::ShowLearning {}) {
        "learning_unavailable"
    } else {
        "unavailable"
    };
    let start = Instant::now();
    let reply = match exchange(session, home, grant, call).await {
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
            return failed(writes, continues, missing, reason)
                .map(|status| json!({"status":status}));
        }
    };
    match &reply.result {
        Outcome::View { .. } => view(session, &reply, start, false),
        Outcome::History { rows, next_before } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"history", "valid_ms":left.as_millis(), "writable":reply.writable,
                "revision":reply.persona_revision.to_string(),
                "rows":rows.iter().map(entry).collect::<Vec<_>>(),
                "next":next_before.map(|revision| revision.to_string()),
            }))
        }
        Outcome::Review {
            review,
            review_until,
            changes,
            learned_changes,
            name_becomes_visible,
            unmapped,
            unmapped_more,
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let mut fields = Vec::new();
            for row in changes {
                if !fields.contains(&row.field) {
                    fields.push(row.field);
                }
            }
            let confirm = Confirm {
                expected: reply.persona_revision.to_string(),
                // The rule for learning has a review of its own.
                change: wish
                    .filter(|wish| !matches!(wish, Wish::Learning { .. }))
                    .ok_or(Failure::Changed)?,
                review: review.clone(),
                review_until: review_until.to_string(),
                // Made once for this review and never again.
                request_id: token()?,
                share_name: *name_becomes_visible,
                fields,
                handle: String::new(),
            };
            let confirm = sealed(session, home, grant, confirm)?;
            Ok(json!({
                "status":"review", "valid_ms":left.as_millis(),
                "changes":changes.iter().map(difference).collect::<Vec<_>>(),
                "learned_changes":learned_changes.iter().map(learned).collect::<Vec<_>>(),
                "name_becomes_visible":name_becomes_visible,
                "unmapped":unmapped, "unmapped_more":unmapped_more, "confirm":confirm,
            }))
        }
        Outcome::Learning {
            chosen,
            inherited,
            enabled,
            selectable,
        } => {
            let left = lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({
                "status":"learning", "valid_ms":left.as_millis(), "writable":reply.writable,
                "revision":reply.persona_revision.to_string(),
                // Null means that the definition decides.
                "chosen":chosen.as_ref().map(rule), "inherited":rule(inherited),
                "enabled":enabled, "selectable":selectable,
            }))
        }
        Outcome::LearningReview {
            review,
            review_until,
            previous,
            next,
            inherits,
        } => {
            let left = lease(session, &reply, reply.expires_at.min(*review_until), start)?;
            let confirm = Confirm {
                expected: reply.persona_revision.to_string(),
                change: wish
                    .filter(|wish| matches!(wish, Wish::Learning { .. }))
                    .ok_or(Failure::Changed)?,
                review: review.clone(),
                review_until: review_until.to_string(),
                // Made once for this review and never again.
                request_id: token()?,
                share_name: false,
                fields: Vec::new(),
                handle: String::new(),
            };
            let confirm = sealed(session, home, grant, confirm)?;
            Ok(json!({
                "status":"learning_review", "valid_ms":left.as_millis(),
                "previous":rule(previous), "next":rule(next), "inherits":inherits,
                "confirm":confirm,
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
        Outcome::Exported { toml, digest } => {
            lease(session, &reply, reply.expires_at, start)?;
            Ok(json!({"status":"exported", "toml":toml, "digest":digest}))
        }
        Outcome::Refused { reason, field } => {
            Ok(json!({"status":"refused", "reason":reason, "field":field}))
        }
        Outcome::Unchanged {} => Ok(json!({"status":"unchanged"})),
        Outcome::Protected {} => Ok(json!({"status":"protected"})),
        Outcome::Conflict {} => Ok(reread(session, home, grant).await),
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
        .persona_editor_if_current(&session.selection, grant, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
}

/// The limits of a request are checked here, so that a wrong entry keeps the
/// form open and does not look like a missing function.
fn valid(session: &Session, grant: NonZeroU64, call: &Call) -> Result<bool> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    let request = Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        action: call.clone(),
    };
    Ok(request.validate().is_ok())
}

/// The refused change was not stored. The page compares its draft with the
/// current values.
async fn reread(session: &Session, home: &Path, grant: NonZeroU64) -> Value {
    let start = Instant::now();
    exchange(session, home, grant, Call::Show {})
        .await
        .ok()
        .and_then(|reply| view(session, &reply, start, true).ok())
        .unwrap_or_else(|| json!({"status":"conflict"}))
}

fn view(session: &Session, reply: &Reply, start: Instant, conflict: bool) -> Result<Value> {
    let Outcome::View {
        fields,
        created_at,
        age_years,
        next_anniversary,
    } = &reply.result
    else {
        return Err(Failure::Changed);
    };
    let left = lease(session, reply, reply.expires_at, start)?;
    Ok(json!({
        "status":"view", "valid_ms":left.as_millis(), "writable":reply.writable,
        "revision":reply.persona_revision.to_string(), "conflict":conflict,
        // Null means unknown and never becomes zero.
        "created_at":created_at.map(|time| time.to_string()),
        "age_years":age_years, "next_anniversary":next_anniversary,
        "fields":fields.iter().map(project).collect::<Vec<_>>(),
    }))
}

/// A row for one language stays a row of its own.
fn project(row: &Row) -> Value {
    json!({
        "field":row.field, "language":row.language, "origin":row.origin, "value":row.value,
    })
}

fn difference(row: &Difference) -> Value {
    json!({
        "field":row.field, "language":row.language,
        "previous":row.previous, "current":row.current,
    })
}

fn learned(row: &LearnedDifference) -> Value {
    json!({
        "field":row.slot.field, "scope":row.slot.scope,
        "previous":row.previous, "current":row.current,
    })
}

/// The page always gets the fields, also when there are none.
fn rule(rule: &Learning) -> Value {
    json!({"mode":rule.mode, "automatic_fields":rule.automatic_fields})
}

fn entry(row: &HistoryRow) -> Value {
    json!({
        "revision":row.revision.to_string(), "source":row.source,
        "restored_revision":row.restored_revision.map(|revision| revision.to_string()),
        "recorded_at":row.recorded_at.map(|time| time.to_string()),
        "receipt":row.receipt,
        "changes":row.changes.iter().map(difference).collect::<Vec<_>>(),
        "learned_changes":row.learned_changes.iter().map(learned).collect::<Vec<_>>(),
        "learned_value_forgotten":row.learned_value_forgotten,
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

/// Seals a new confirmation and shows it on the enrolled device.
fn sealed(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    mut confirm: Confirm,
) -> Result<Confirm> {
    confirm.handle = proof(session, grant, &confirm)?;
    offer(session, home, &confirm)?;
    Ok(confirm)
}

/// Binds the confirmation to this login, selection, grant and the exact host
/// preview with its request ID.
fn proof(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<String> {
    seal(&(&session.binding, &session.selected, grant), confirm)
}

fn seal(scope: &impl Serialize, confirm: &Confirm) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/persona-editor/v1",
        scope,
        &confirm.expected,
        &confirm.change,
        &confirm.review,
        &confirm.review_until,
        &confirm.request_id,
        confirm.share_name,
        &confirm.fields,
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

/// The names of the fields only, never a value.
fn summary(instance: &str, confirm: &Confirm) -> String {
    let mut text = format!("UIA {instance} · {}", confirm.change.summary());
    if !confirm.fields.is_empty() {
        let names: Vec<_> = confirm.fields.iter().map(|row| field_name(*row)).collect();
        text.push_str(" · ");
        text.push_str(&names.join(", "));
    }
    if confirm.share_name {
        text.push_str(" · Name wird für andere sichtbar");
    }
    text.push_str(" · Prüfsumme ");
    text.push_str(&confirm.handle);
    text
}

fn field_name(field: Field) -> &'static str {
    match field {
        Field::Name => "Name",
        Field::SelfDescription => "Selbstbeschreibung",
        Field::Gender => "Geschlecht",
        Field::Pronouns => "Pronomen",
        Field::FormOfAddress => "Anrede der UIA",
        Field::UserFormOfAddress => "Anrede für dich",
        Field::Language => "Sprache",
        Field::Age => "Alter",
        Field::Traits => "Eigenschaften",
        Field::Humor => "Humor",
        Field::CommunicationStyle => "Kommunikationsstil",
        Field::WorkingStyle => "Arbeitsstil",
        Field::Interests => "Interessen",
        Field::RelationshipStyle => "Beziehungsstil",
        Field::Initiative => "Initiative",
        Field::Anniversary => "Jahrestag",
    }
}

/// None follows the installed definition.
fn rule_name(rule: Option<&Learning>) -> String {
    let Some(rule) = rule else {
        return "folgt der Definition".into();
    };
    match rule.mode {
        LearningMode::Off => "aus".into(),
        LearningMode::Proposals => "Vorschläge".into(),
        LearningMode::Automatic => {
            let names: Vec<_> = rule
                .automatic_fields
                .iter()
                .map(|field| learned_name(*field))
                .collect();
            format!("automatisch für {}", names.join(", "))
        }
    }
}

fn learned_name(field: LearnedField) -> &'static str {
    field_name(match field {
        LearnedField::CommunicationStyle => Field::CommunicationStyle,
        LearnedField::Interests => Field::Interests,
        LearnedField::SelfDescription => Field::SelfDescription,
        LearnedField::WorkingStyle => Field::WorkingStyle,
    })
}

/// A missing function must neither end the login nor close the conversation,
/// and a change without an answer may have taken effect. The host refuses a
/// further step when its state has changed. `missing` names the function, so
/// that a page without an answer never looks like an empty one.
fn failed(
    writes: bool,
    continues: bool,
    missing: &'static str,
    reason: Failure,
) -> Result<&'static str> {
    match reason {
        _ if writes => Ok("uncertain"),
        Failure::Denied if continues => Ok("conflict"),
        Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok(missing),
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

    fn name(text: &str) -> Value {
        json!({"kind":"edit","fields":[
            {"field":"name","edit":{"kind":"set","value":{"kind":"text","text":text}}},
            {"field":"humor","edit":{"kind":"inherit"}},
        ]})
    }

    fn confirm() -> Value {
        json!({
            "expected":"4", "change":name("Mira"), "review":"ab".repeat(32),
            "review_until":UNTIL, "request_id":"request-1", "share_name":true,
            "fields":["name","humor"], "handle":"cd".repeat(32),
        })
    }

    #[test]
    fn only_known_operations_and_members_are_accepted() {
        for known in [
            json!({"op":"show"}),
            json!({"op":"learning"}),
            json!({"op":"export"}),
            json!({"op":"history","before":null}),
            json!({"op":"history","before":"7"}),
            json!({"op":"preview","expected":"0","change":name("Mira")}),
            json!({"op":"preview","expected":"3","change":{"kind":"restore","revision":"1"}}),
            json!({"op":"preview","expected":"3","change":{"kind":"import_toml","text":"x"}}),
            json!({"op":"preview","expected":"3","change":{
                "kind":"import_markdown","identity":"x","personality":null,"user":null,
            }}),
            json!({"op":"preview","expected":"3","change":{"kind":"learning","choice":null}}),
            json!({"op":"preview","expected":"3","change":{
                "kind":"learning",
                "choice":{"mode":"automatic","automatic_fields":["interests"]},
            }}),
            json!({"op":"apply","confirm":confirm()}),
            json!({"op":"renew","confirm":confirm()}),
        ] {
            assert!(parse(known.clone()).is_ok(), "{known}");
        }
        let mut wider = confirm();
        wider["access"] = json!("edit");
        for unknown in [
            json!({"op":"show","all":true}),
            json!({"op":"release"}),
            json!({"op":"preview","expected":"3","change":{
                "kind":"learning","choice":{"mode":"always"},
            }}),
            json!({"op":"history","before":7}),
            json!({"op":"preview","expected":3,"change":name("Mira")}),
            json!({"op":"preview","expected":"3","change":{"kind":"restore","revision":1}}),
            json!({"op":"preview","expected":"3","change":{"kind":"edit","fields":[
                {"field":"humor","language":"de","edit":{"kind":"inherit"}},
            ]}}),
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
        let largest = u64::MAX - 1;
        assert!(matches!(number(&largest.to_string()), Ok(value) if value == largest));
        for wrong in ["", "00", "+1", " 1", "1.0", "-1", &u64::MAX.to_string()] {
            assert!(matches!(number(wrong), Err(Failure::Invalid)), "{wrong}");
        }
        for wrong in ["+1", "01"] {
            let wish = Wish::Restore {
                revision: wrong.into(),
            };
            assert!(wish.change().is_err());
        }
    }

    #[test]
    fn only_the_confirmation_needs_the_enrolled_device() {
        assert!((SLOT.needs_device)(&json!({"op":"apply"})));
        for op in ["show", "learning", "history", "preview", "renew", "export"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
    }

    #[test]
    fn documents_have_lf_before_they_are_sealed_and_sent() -> TestResult {
        let toml = Wish::ImportToml {
            text: "a = 1\r\nb = 2\n".into(),
        }
        .normalized();
        assert!(matches!(&toml, Wish::ImportToml { text } if text == "a = 1\nb = 2\n"));
        assert!(matches!(
            toml.change(),
            Ok(Change::ImportToml { text }) if text == "a = 1\nb = 2\n"
        ));
        let markdown: Wish = serde_json::from_value(json!({
            "kind":"import_markdown","identity":"# A\r\n","user":"B\r\n",
        }))?;
        assert!(matches!(
            markdown.normalized(),
            Wish::ImportMarkdown { identity: Some(identity), personality: None, user: Some(user) }
                if identity == "# A\n" && user == "B\n"
        ));
        Ok(())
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
            ("change", name("Sol")),
            ("review", json!("ef".repeat(32))),
            ("review_until", json!("2026-05-01T10:00:01Z")),
            ("request_id", json!("request-2")),
            ("share_name", json!(false)),
            ("fields", json!(["name"])),
        ] {
            let mut changed = confirm();
            changed[member] = other;
            assert_ne!(original, sealed(changed, "login")?, "{member}");
        }
        // The handle is the proof itself.
        let mut handled = confirm();
        handled["handle"] = json!("");
        assert_eq!(original, sealed(handled, "login")?);
        Ok(())
    }

    #[test]
    fn another_attempt_sends_the_same_request_until_the_review_ends() -> TestResult {
        let first: Confirm = serde_json::from_value(confirm())?;
        // The page returns what it received.
        let second: Confirm = serde_json::from_value(serde_json::to_value(&first)?)?;
        let calls = [first.call(), second.call()]
            .map(|call| call.map(|call| serde_json::to_value(&call).ok()));
        let [Ok(Some(one)), Ok(Some(two))] = calls else {
            return Err("call".into());
        };
        assert_eq!(one, two);
        assert_eq!(one["request_id"], json!("request-1"));
        assert_eq!(one["share_name"], json!(true));
        let until: Timestamp = UNTIL.parse()?;
        let second = |offset| until.checked_add(jiff::SignedDuration::from_secs(offset));
        assert_eq!(
            remaining(until, second(-30)?),
            Some(Duration::from_secs(30))
        );
        assert_eq!(remaining(until, second(-900)?), Some(LEASE));
        assert_eq!(remaining(until, until), None);
        assert_eq!(remaining(until, second(1)?), None);
        for wrong in ["2026-05-01T12:00:00+02:00", "soon", ""] {
            let mut changed = confirm();
            changed["review_until"] = json!(wrong);
            let changed: Confirm = serde_json::from_value(changed)?;
            assert!(matches!(changed.call(), Err(Failure::Invalid)));
        }
        Ok(())
    }

    #[test]
    fn the_device_sees_field_names_and_never_values() -> TestResult {
        let edit: Confirm = serde_json::from_value(confirm())?;
        let text = summary("mira-1", &edit);
        for part in ["mira-1", "Änderung", "Name, Humor", "für andere sichtbar"] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.ends_with(&edit.handle));
        assert!(!text.contains("Mira"));
        // What the page returns still names the fields of these changes.
        for change in [
            json!({"kind":"restore","revision":"1"}),
            json!({"kind":"import_toml","text":"humor = \"Mira\""}),
            json!({"kind":"import_markdown","identity":"Mira","personality":null,"user":null}),
        ] {
            let mut other = confirm();
            other["change"] = change;
            let other: Confirm = serde_json::from_value(other)?;
            let text = summary("mira-1", &other);
            assert!(text.contains("Name, Humor"), "{text}");
            assert!(!text.contains("Mira"));
        }
        Ok(())
    }

    #[test]
    fn a_lost_change_is_uncertain_and_a_missing_function_only_a_status() {
        for reason in [
            Failure::Offline,
            Failure::Denied,
            Failure::Unsupported,
            Failure::Invalid,
            Failure::Busy,
        ] {
            assert!(matches!(
                failed(true, false, "unavailable", reason),
                Ok("uncertain")
            ));
        }
        assert!(matches!(
            failed(false, true, "unavailable", Failure::Denied),
            Ok("conflict")
        ));
        for reason in [Failure::Denied, Failure::Unsupported, Failure::Invalid] {
            for missing in ["unavailable", "learning_unavailable"] {
                assert!(matches!(
                    failed(false, false, missing, reason),
                    Ok(status) if status == missing
                ));
            }
        }
        assert!(matches!(
            failed(false, false, "unavailable", Failure::Offline),
            Err(Failure::Offline)
        ));
    }

    #[test]
    fn unknown_stays_null_and_a_language_has_its_own_row() -> TestResult {
        let rows: Vec<Row> = serde_json::from_value(json!([
            {"field":"pronouns","origin":"unset"},
            {"field":"pronouns","language":"de","origin":"owner",
             "value":{"kind":"labels","labels":["sie"]}},
        ]))?;
        let rows: Vec<_> = rows.iter().map(project).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("language"), Some(&Value::Null));
        assert_eq!(rows[0].get("value"), Some(&Value::Null));
        assert_eq!(rows[1]["language"], json!("de"));
        assert_eq!(rows[1]["value"]["labels"], json!(["sie"]));
        let row: HistoryRow = serde_json::from_value(json!({
            "revision":u64::MAX, "source":"unknown", "changes":[],
            "learned_changes":[], "learned_value_forgotten":true,
        }))?;
        let row = entry(&row);
        assert_eq!(row["revision"], json!(u64::MAX.to_string()));
        for member in ["restored_revision", "recorded_at", "receipt"] {
            assert_eq!(row.get(member), Some(&Value::Null), "{member}");
        }
        Ok(())
    }

    #[test]
    fn a_learning_rule_is_sealed_and_named_as_chosen() -> TestResult {
        let chosen = |choice: Value| -> std::result::Result<Confirm, serde_json::Error> {
            let mut value = confirm();
            value["change"] = json!({"kind":"learning","choice":choice});
            value["fields"] = json!([]);
            value["share_name"] = json!(false);
            serde_json::from_value(value)
        };
        let mut seals = Vec::new();
        for (choice, name) in [
            (Value::Null, "folgt der Definition"),
            (json!({"mode":"off"}), "aus"),
            (json!({"mode":"proposals"}), "Vorschläge"),
            (
                json!({"mode":"automatic","automatic_fields":["interests"]}),
                "automatisch für Interessen",
            ),
            (
                json!({"mode":"automatic",
                       "automatic_fields":["communication_style","interests"]}),
                "automatisch für Kommunikationsstil, Interessen",
            ),
        ] {
            let first = chosen(choice)?;
            let text = summary("mira-1", &first);
            assert!(
                text.contains(&format!("Persönlichkeit: Lernregel {name} · ")),
                "{text}"
            );
            let seal = |confirm: &Confirm| seal(&"login", confirm).map_err(|_| "seal");
            let sealed = seal(&first)?;
            assert!(!seals.contains(&sealed), "{name}");
            // The page returns what it received.
            let second: Confirm = serde_json::from_value(serde_json::to_value(&first)?)?;
            assert_eq!(sealed, seal(&second)?);
            seals.push(sealed);
        }
        Ok(())
    }

    #[test]
    fn a_rule_always_names_its_fields() -> TestResult {
        let off: Learning = serde_json::from_value(json!({"mode":"off"}))?;
        assert_eq!(rule(&off), json!({"mode":"off","automatic_fields":[]}));
        Ok(())
    }
}
