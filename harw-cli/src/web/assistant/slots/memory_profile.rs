//! What the conversation may use from the memories of this device. Nothing is
//! kept here: every step reads the profile again and recomputes its handles.
//! A change names only spaces already in use, needs a fresh code from the
//! enrolled device and is sent once. Without an answer it stays uncertain.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantMemoryAction as Call, AssistantMemoryNarrowing as Narrowing,
    AssistantMemoryPreset as Preset, AssistantMemoryProfileAction as ProfileCall,
    AssistantMemoryProfileView as View, AssistantMemoryReply as Reply,
    AssistantMemoryRequest as Request, AssistantMemoryResult as Outcome,
    AssistantMemoryRetention as Retention, SdkError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing};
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
        /// Revision of the pin that the page shows.
        expected: String,
        choice: Choice,
    },
    Apply {
        confirm: Confirm,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Choice {
    /// Follows the device's selection, also when that changes.
    Follow {},
    /// Handles of the sources to keep, and whether the target stays.
    Only {
        read: Vec<String>,
        write: bool,
    },
    None {},
}

/// Everything that the confirmation repeats. The browser returns it unchanged.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    expected: String,
    sharing: String,
    preset: Preset,
    automatic_recall: bool,
    narrowed: Option<Narrowing>,
    handle: String,
}

impl Confirm {
    fn call(&self) -> Result<Call> {
        Ok(Call::Profile {
            action: ProfileCall::Select {
                expected: number(&self.expected)?,
                preset: self.preset,
                automatic_recall: self.automatic_recall,
                narrowed: self.narrowed.clone(),
            },
        })
    }

    fn sharing(&self) -> Result<NonZeroU64> {
        NonZeroU64::new(number(&self.sharing)?).ok_or(Failure::Invalid)
    }
}

/// JavaScript loses digits of a large integer, so a revision is always the
/// exact decimal text the page sent before. Zero means no pin.
fn number(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| *number < u64::MAX && number.to_string() == text)
        .ok_or(Failure::Invalid)
}

/// The host admits this path through the conversation rights. Whether the
/// device may also change the profile is reported only in the answer.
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
    let (expected, choice) = match operation {
        Operation::Show {} => (None, None),
        Operation::Preview { expected, choice } => (Some(number(&expected)?), Some(choice)),
        Operation::Apply { confirm } => return apply(session, home, access, grant, &confirm).await,
    };
    let shown = match read(session, home, grant).await? {
        Read::Older(answer) => return Ok(answer),
        Read::Missing => return Ok(json!({"status":"unavailable"})),
        Read::Profile(shown) => shown,
    };
    let handles = shown.handles(&(&session.binding, &session.selected, grant))?;
    let (Some(expected), Some(choice)) = (expected, choice) else {
        return Ok(shown.answer(&handles));
    };
    if shown.view.revision != expected {
        return Ok(json!({"status":"conflict"}));
    }
    if !shown.can_change {
        return Ok(json!({"status":"protected"}));
    }
    let narrowed = match narrowing(&shown.view, &choice, &handles)? {
        Ok(narrowed) => narrowed,
        Err(status) => return Ok(json!({"status":status})),
    };
    let mut confirm = Confirm {
        expected: expected.to_string(),
        sharing: shown.sharing.to_string(),
        // Both go back exactly as the host showed them.
        preset: shown.view.preset,
        automatic_recall: shown.view.automatic_recall,
        narrowed,
        handle: String::new(),
    };
    validate(session, grant, &confirm)?;
    confirm.handle = proof(session, grant, &confirm)?;
    offer(session, home, &confirm)?;
    Ok(json!({"status":"review", "valid_ms":shown.left.as_millis(), "confirm":confirm}))
}

async fn apply(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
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
    // A wrong request must not use up the code.
    validate(session, grant, confirm)?;
    let (call, sharing) = (confirm.call()?, confirm.sharing()?);
    session
        .binding
        .authorize(
            home,
            &confirm.handle,
            access.code.as_deref().ok_or(Failure::Review)?,
        )
        .map_err(|()| Failure::Review)?;
    let reply = match exchange(session, home, grant, Some(sharing), call).await {
        Ok((reply, _)) => reply,
        Err(error) => {
            // Only a withdrawn grant ends the view. No other failure may hide
            // that the change can have arrived.
            if matches!(Failure::from(error), Failure::Denied | Failure::Unsupported)
                && let Err(lost @ Failure::Denied) = session.refresh_permissions().await
            {
                return Err(lost);
            }
            return Ok(json!({"status":"uncertain"}));
        }
    };
    Ok(match &reply.result {
        // The change is stored, so a late answer is still the truth.
        Outcome::Changed { revision, replay } => json!({
            "status":"applied", "revision":revision.to_string(), "replay":replay,
        }),
        Outcome::Conflict { .. } => json!({"status":"conflict"}),
        _ => json!({"status":"uncertain"}),
    })
}

enum Read {
    /// The host does not know the function. Its sources still apply.
    Older(Value),
    /// The host refused the read, for example without an owner device.
    Missing,
    Profile(Shown),
}

struct Shown {
    view: Box<View>,
    sharing: NonZeroU64,
    partial: bool,
    can_change: bool,
    left: Duration,
}

/// The overview works on every host. Only its connection shows whether this
/// one knows the profile, because a refusal looks like a missing right.
async fn read(session: &mut Session, home: &Path, grant: NonZeroU64) -> Result<Read> {
    let start = Instant::now();
    let Some((overview, known)) = ask(session, home, grant, None, Call::Overview).await? else {
        return Ok(Read::Missing);
    };
    if !known {
        let left = lease(session, &overview, start)?;
        return older(&overview, left)
            .map(Read::Older)
            .ok_or(Failure::Changed);
    }
    let sharing = overview.sharing_revision;
    let start = Instant::now();
    let inspect = Call::Profile {
        action: ProfileCall::Inspect,
    };
    let Some((reply, _)) = ask(session, home, grant, Some(sharing), inspect).await? else {
        return Ok(Read::Missing);
    };
    let left = lease(session, &reply, start)?;
    let Outcome::Profile { profile } = reply.result else {
        return Err(Failure::Changed);
    };
    Ok(Read::Profile(Shown {
        can_change: profile.can_change && reply.access.select,
        view: profile,
        sharing,
        partial: reply.partial,
        left,
    }))
}

/// One read. None means that this host or grant does not offer it. That must
/// neither end the login nor close the conversation.
async fn ask(
    session: &mut Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> Result<Option<(Reply, bool)>> {
    let reason = match exchange(session, home, grant, sharing, call).await {
        Ok((reply, known)) if reply.grant_revision == grant => return Ok(Some((reply, known))),
        Ok(_) => return Err(Failure::Changed),
        Err(error) => Failure::from(error),
    };
    match reason {
        Failure::Denied | Failure::Unsupported => {
            session.refresh_permissions().await?;
            Ok(None)
        }
        Failure::Invalid => Ok(None),
        _ => Err(reason),
    }
}

/// One exchange. It is never repeated here.
async fn exchange(
    session: &Session,
    home: &Path,
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    call: Call,
) -> std::result::Result<(Reply, bool), SdkError> {
    session
        .client
        .memory_if_current(&session.selection, grant, sharing, call, || {
            session.source.verify().is_ok()
                && session.binding.current(home)
                && session.expires > Instant::now()
                && session
                    .grant_until
                    .is_some_and(|until| until > Instant::now())
        })
        .await
}

fn validate(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<()> {
    let label = session.selection.presentation().ok_or(Failure::Changed)?;
    Request {
        instance: label.instance.clone(),
        definition: label.definition.clone(),
        config_revision: label.config_revision,
        grant_revision: grant,
        sharing_revision: Some(confirm.sharing()?),
        action: confirm.call()?,
    }
    .validate()
    .map_err(|_| Failure::Invalid)
}

/// The time that remains for one answer.
fn lease(session: &Session, reply: &Reply, start: Instant) -> Result<Duration> {
    let until = grant_deadline(start, reply.checked_at, reply.expires_at)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Failure::Page);
    }
    Ok(left)
}

fn older(reply: &Reply, left: Duration) -> Option<Value> {
    let Outcome::Overview {
        sources,
        read,
        write,
        ..
    } = &reply.result
    else {
        return None;
    };
    let sources: Vec<Value> = sources
        .iter()
        .map(|row| {
            json!({
                "space":row.space, "shared":row.shared, "project":row.project,
                "online":row.online, "read":read.contains(&row.space),
                "write":write.as_ref() == Some(&row.space),
            })
        })
        .collect();
    Some(json!({"status":"older", "valid_ms":left.as_millis(), "sources":sources}))
}

/// Names one source of exactly this state without carrying its space.
fn handle(scope: &impl Serialize, sharing: NonZeroU64, view: &View, space: &str) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/memory-profile-source/v1",
        scope,
        sharing,
        view.revision,
        view.selection_revision,
        space,
    ))
    .map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string())
}

/// A partial answer leaves out hidden names, so an empty list proves nothing.
fn scope(narrowed: Option<&Narrowing>, partial: bool) -> &'static str {
    match narrowed {
        None => "follow",
        Some(limit) if limit.read.is_empty() && limit.write.is_none() && !partial => "none",
        Some(_) => "only",
    }
}

impl Shown {
    /// Every source with its handle.
    fn handles(&self, scope: &impl Serialize) -> Result<Vec<(String, String)>> {
        let rows = self.view.sources.iter();
        rows.map(|row| {
            let handle = handle(scope, self.sharing, &self.view, &row.space)?;
            Ok((handle, row.space.clone()))
        })
        .collect()
    }

    /// Null means unknown and never no or zero.
    fn answer(&self, handles: &[(String, String)]) -> Value {
        let view = &*self.view;
        let sources: Vec<Value> = view
            .sources
            .iter()
            .zip(handles)
            .map(|(row, (handle, _))| {
                json!({
                    "handle":handle, "space":row.space, "kind":row.kind,
                    "residence":row.residence, "online":row.online, "writable":row.writable,
                    "locked":row.locked,
                    "verified_at":row.verified_at.map(|time| time.to_string()),
                    "read":view.read.contains(&row.space),
                    "write":view.write.as_ref() == Some(&row.space),
                })
            })
            .collect();
        json!({
            "status":"profile", "valid_ms":self.left.as_millis(), "partial":self.partial,
            "can_change":self.can_change, "revision":view.revision.to_string(),
            "pinned":view.pinned, "scope":scope(view.narrowed.as_ref(), self.partial),
            "preset":view.preset, "automatic_recall":view.automatic_recall,
            "automatic_recall_available":view.automatic_recall_available,
            "sources":sources, "runtime_node":view.runtime_node,
            "processor":view.processor.as_ref().map(|route| json!({
                "provider":route.provider, "model":route.model, "remote":route.remote,
            })),
            "transcript":{
                "residence":view.transcript.residence, "synced":view.transcript.synced,
            },
            "disclosure":view.disclosure,
            "retention":match view.retention {
                Retention::Unknown => None,
                known => Some(known),
            },
            "capture":view.capture,
        })
    }
}

/// Turns a choice into a limit. It can only leave out what is in use, because
/// the source list also names spaces that this device never selected. The
/// inner error is a status for the page.
fn narrowing(
    view: &View,
    choice: &Choice,
    handles: &[(String, String)],
) -> Result<std::result::Result<Option<Narrowing>, &'static str>> {
    let limit = match choice {
        Choice::Follow {} => None,
        Choice::None {} => Some(Narrowing {
            read: Vec::new(),
            write: None,
        }),
        Choice::Only { read, write } => {
            if read.is_empty() && !write || *write && view.write.is_none() {
                return Err(Failure::Invalid);
            }
            let mut kept = Vec::with_capacity(read.len().min(view.read.len()));
            for chosen in read {
                let space = handles
                    .iter()
                    .find(|(handle, space)| handle == chosen && view.read.contains(space))
                    .map(|(_, space)| space);
                let Some(space) = space else {
                    return Ok(Err("conflict"));
                };
                if kept.contains(&space) {
                    return Err(Failure::Invalid);
                }
                kept.push(space);
            }
            let same = kept.len() == view.read.len() && *write == view.write.is_some();
            if same {
                return Ok(Err("unchanged"));
            }
            let kept = view.read.iter().filter(|space| kept.contains(space));
            Some(Narrowing {
                read: kept.cloned().collect(),
                write: view.write.clone().filter(|_| *write),
            })
        }
    };
    if limit == view.narrowed {
        return Ok(Err("unchanged"));
    }
    Ok(Ok(limit))
}

/// Binds the confirmation to this login, selection and grant.
fn proof(session: &Session, grant: NonZeroU64, confirm: &Confirm) -> Result<String> {
    seal(&(&session.binding, &session.selected, grant), confirm)
}

fn seal(scope: &impl Serialize, confirm: &Confirm) -> Result<String> {
    let bytes = serde_json::to_vec(&(
        "web/memory-profile/v1",
        scope,
        &confirm.expected,
        &confirm.sharing,
        confirm.preset,
        confirm.automatic_recall,
        &confirm.narrowed,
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
    let change = match &confirm.narrowed {
        None => "folgt der Speicherauswahl des Geräts".to_owned(),
        Some(limit) if limit.read.is_empty() && limit.write.is_none() => {
            "nutzt keinen ausgewählten Speicher".to_owned()
        }
        Some(limit) => {
            let read = if limit.read.is_empty() {
                "nichts".to_owned()
            } else {
                limit.read.join(", ")
            };
            let write = limit.write.as_deref().unwrap_or("nirgends");
            format!("liest nur {read} / neue Einträge {write}")
        }
    };
    format!(
        "UIA {instance} · Gedächtnis dieses Gesprächs: {change} · Revision {} · Prüfsumme {}",
        confirm.expected, confirm.handle
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn parse(value: Value) -> Result<Operation> {
        serde_json::from_value(value).map_err(|_| Failure::Invalid)
    }

    fn view(narrowed: Value) -> std::result::Result<View, serde_json::Error> {
        let source = |space: &str| {
            json!({
                "space":space, "kind":"personal", "residence":"host",
                "online":true, "writable":true,
            })
        };
        let mut view = json!({
            "preset":"cloud_personal", "class":"cloud", "revision":4, "pinned":true,
            "automatic_recall":false, "automatic_recall_available":false,
            "selection_revision":2, "read":["a","b"], "write":"b",
            // Approved, but not selected by the device.
            "sources":[source("a"), source("b"), source("other")],
            "runtime_node":"gateway",
            "transcript":{"residence":"host","synced":true},
            "disclosure":"per_approval", "retention":{"kind":"unknown"},
            "allowed_presets":["cloud_personal"], "can_change":true,
        });
        if !narrowed.is_null() {
            view["narrowed"] = narrowed;
        }
        serde_json::from_value(view)
    }

    fn shown(narrowed: Value, partial: bool) -> std::result::Result<Shown, serde_json::Error> {
        Ok(Shown {
            view: Box::new(view(narrowed)?),
            sharing: NonZeroU64::MIN,
            partial,
            can_change: true,
            left: LEASE,
        })
    }

    fn confirm() -> Value {
        json!({
            "expected":"4", "sharing":"7", "preset":"cloud_personal",
            "automatic_recall":false, "narrowed":{"read":["a"]}, "handle":"cd".repeat(32),
        })
    }

    #[test]
    fn only_known_operations_and_members_are_accepted() {
        for known in [
            json!({"op":"show"}),
            json!({"op":"preview","expected":"0","choice":{"kind":"follow"}}),
            json!({"op":"preview","expected":"4","choice":{"kind":"none"}}),
            json!({"op":"preview","expected":"4","choice":{
                "kind":"only","read":["ab".repeat(32)],"write":false,
            }}),
            json!({"op":"apply","confirm":confirm()}),
        ] {
            assert!(parse(known.clone()).is_ok(), "{known}");
        }
        let mut wider = confirm();
        wider["can_change"] = json!(true);
        for unknown in [
            json!({"op":"show","all":true}),
            json!({"op":"preview","expected":4,"choice":{"kind":"none"}}),
            json!({"op":"preview","expected":"4","choice":{"kind":"none","recall":true}}),
            json!({"op":"preview","expected":"4","choice":{"kind":"only","read":[]}}),
            json!({"op":"preview","expected":"4","choice":{"kind":"add","read":["a"]}}),
            json!({"op":"apply","confirm":wider}),
            json!({"op":"apply"}),
            Value::Null,
        ] {
            assert!(parse(unknown.clone()).is_err(), "{unknown}");
        }
    }

    #[test]
    fn only_the_confirmation_needs_the_enrolled_device() {
        assert!((SLOT.needs_device)(&json!({"op":"apply"})));
        for op in ["show", "preview"] {
            assert!(!(SLOT.needs_device)(&json!({"op":op})));
        }
        assert!(!(SLOT.needs_device)(&Value::Null));
    }

    #[test]
    fn a_handle_belongs_to_one_state_and_one_source() -> TestResult {
        let view = view(Value::Null)?;
        let text = |scope: &str, sharing: u64, view: &View, space: &str| {
            NonZeroU64::new(sharing).and_then(|sharing| handle(&scope, sharing, view, space).ok())
        };
        let first = text("grant 1", 7, &view, "a");
        assert!(first.is_some());
        assert_eq!(first, text("grant 1", 7, &view, "a"));
        assert_ne!(first, text("grant 2", 7, &view, "a"));
        assert_ne!(first, text("grant 1", 8, &view, "a"));
        assert_ne!(first, text("grant 1", 7, &view, "b"));
        let mut later = view.clone();
        later.revision += 1;
        assert_ne!(first, text("grant 1", 7, &later, "a"));
        let mut later = view;
        later.selection_revision += 1;
        assert_ne!(first, text("grant 1", 7, &later, "a"));
        Ok(())
    }

    #[test]
    fn a_choice_only_leaves_out_what_is_in_use() -> TestResult {
        let open = shown(Value::Null, false)?;
        let Ok(handles) = open.handles(&"login") else {
            return Err("handles".into());
        };
        let of = |space: &str| -> String {
            let row = handles.iter().find(|(_, name)| name == space);
            row.map(|(handle, _)| handle.clone()).unwrap_or_default()
        };
        let only = |read: &[&str], write| Choice::Only {
            read: read.iter().map(|space| of(space)).collect(),
            write,
        };
        let ask = |view: &View, choice: &Choice| narrowing(view, choice, &handles);
        let limit = |read: &[&str], write: Option<&str>| {
            Some(Narrowing {
                read: read.iter().map(|name| (*name).to_owned()).collect(),
                write: write.map(str::to_owned),
            })
        };
        // The order of the profile stays, whatever the page sends.
        assert!(matches!(
            ask(&open.view, &only(&["b", "a"], false)),
            Ok(Ok(found)) if found == limit(&["a", "b"], None)
        ));
        assert!(matches!(
            ask(&open.view, &only(&[], true)),
            Ok(Ok(found)) if found == limit(&[], Some("b"))
        ));
        assert!(matches!(
            ask(&open.view, &Choice::None {}),
            Ok(Ok(found)) if found == limit(&[], None)
        ));
        for same in [Choice::Follow {}, only(&["a", "b"], true)] {
            assert!(matches!(ask(&open.view, &same), Ok(Err("unchanged"))));
        }
        // Listed, but not in use, and not listed at all.
        assert!(matches!(
            ask(&open.view, &only(&["other"], false)),
            Ok(Err("conflict"))
        ));
        assert!(matches!(
            ask(&open.view, &only(&["hidden"], false)),
            Ok(Err("conflict"))
        ));
        for wrong in [only(&[], false), only(&["a", "a"], false)] {
            assert!(matches!(ask(&open.view, &wrong), Err(Failure::Invalid)));
        }
        let mut nothing = view(json!({"read":[]}))?;
        (nothing.read, nothing.write) = (Vec::new(), None);
        assert!(matches!(ask(&nothing, &Choice::Follow {}), Ok(Ok(None))));
        assert!(matches!(
            ask(&nothing, &Choice::None {}),
            Ok(Err("unchanged"))
        ));
        assert!(matches!(
            ask(&nothing, &only(&[], true)),
            Err(Failure::Invalid)
        ));
        Ok(())
    }

    #[test]
    fn unknown_values_stay_null_and_a_hidden_part_is_never_nothing() -> TestResult {
        let shown = shown(json!({"read":[]}), true)?;
        let Ok(handles) = shown.handles(&"login") else {
            return Err("handles".into());
        };
        let answer = shown.answer(&handles);
        for member in ["processor", "retention", "capture"] {
            assert_eq!(answer.get(member), Some(&Value::Null), "{member}");
        }
        for member in ["locked", "verified_at"] {
            let found = answer["sources"][0].get(member);
            assert_eq!(found, Some(&Value::Null), "{member}");
        }
        assert_eq!(answer["scope"], json!("only"));
        assert_eq!(answer["revision"], json!("4"));
        assert_eq!(answer["sources"][2]["read"], json!(false));
        assert_eq!(scope(shown.view.narrowed.as_ref(), false), "none");
        Ok(())
    }

    #[test]
    fn the_proof_covers_every_member_and_the_device_sees_the_choice() -> TestResult {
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
            ("sharing", json!("8")),
            ("automatic_recall", json!(true)),
            ("narrowed", json!({"read":["a"],"write":"b"})),
            ("narrowed", Value::Null),
        ] {
            let mut changed = confirm();
            changed[member] = other;
            assert_ne!(original, sealed(changed, "login")?, "{member}");
        }
        let confirm: Confirm = serde_json::from_value(confirm())?;
        let text = summary("mira-1", &confirm);
        for part in ["mira-1", "liest nur a", "Revision 4"] {
            assert!(text.contains(part), "{part}");
        }
        assert!(text.ends_with(&confirm.handle));
        Ok(())
    }
}
