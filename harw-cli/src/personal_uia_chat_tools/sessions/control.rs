//! One more instruction for a chat of the owner, or the end of its running
//! reply. Both are rights of their own and count only for chats that the owner
//! selected one by one.
//!
//! A tool only prepares the action. The host adds the revision of the chat that
//! the owner sees. After the confirmation everything is decided again, and the
//! session host changes the chat at most once: its receipt is asked first, and
//! an answer that never came stays unknown. The text runs with the authority of
//! the chat, and no approval is answered.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_SESSION_TEXT_BYTES, AssistantChatToolClass, AssistantSessionRight as Right,
    AssistantSessionScope as Scope,
};
use harw_session_host::{
    HostError,
    host::session_control::{
        ControlChange, ControlOutcome, ControlRequest, ControlState, SessionController,
        session_revision,
    },
    record::HostedSessionRecord,
    uia_grants::SessionAccess,
};
use harw_tools::{ToolCall, ToolSpec, schema_helpers::string_property};
use harw_tui::i18n::tr_for;
use harw_types::{ContentDigest, ItemId, SessionId};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::json;

use super::{
    super::{
        Adapter, BAD_ARGUMENTS, ENDED, Effect, NOT_NOW, Reply, UsedOutcome, UsedTool, When,
        confirm::{self, Act, Action, Confirm, Outcome, Prepared, Preview},
        context::Context,
        parsed, tool,
    },
    CHANGING, NO_SESSION, One, Sessions, access, inside, named,
};

const INSTRUCT: &str = "prepare_session_instruction";
const STOP: &str = "prepare_session_stop";
const UNREADABLE: &str = "The chat could not be read. Nothing was prepared.";
/// How long the session host may take the control after a confirmation.
const CONTROL_TIME: SignedDuration = SignedDuration::from_secs(30);

/// The session host of this process, by the directory of its remote state.
static CONTROLLERS: Mutex<BTreeMap<PathBuf, SessionController>> = Mutex::new(BTreeMap::new());

/// The gateway calls it after it opened its session host. Without it no chat
/// can be steered or stopped from here.
pub(crate) fn install_session_controller(remote: &Path, controller: SessionController) {
    CONTROLLERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(remote.to_owned(), controller);
}

fn controller(context: &Context) -> Option<SessionController> {
    CONTROLLERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&context.source.remote)
        .cloned()
}

/// The session host as far as a control needs it.
trait Controls {
    /// The stored answer to this request. Never acts.
    fn receipt(&self, request: &ControlRequest<'_>) -> Result<Option<ControlOutcome>, HostError>;
    /// Acts at most once for each request ID.
    fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError>;
}

impl Controls for SessionController {
    fn receipt(&self, request: &ControlRequest<'_>) -> Result<Option<ControlOutcome>, HostError> {
        SessionController::receipt(self, request)
    }

    fn apply(&self, request: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
        SessionController::apply(self, request)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Instruction {
    session: String,
    text: String,
}

pub(in super::super) struct SessionActions {
    context: Arc<Context>,
    confirm: Arc<Confirm>,
}

impl SessionActions {
    pub(in super::super) fn new(context: &Arc<Context>, confirm: &Arc<Confirm>) -> Self {
        Self {
            context: Arc::clone(context),
            confirm: Arc::clone(confirm),
        }
    }

    /// The chat, if this device may do this with it now.
    fn chat(&self, right: Right, session: &str) -> Result<HostedSessionRecord, HostError> {
        let context = &self.context;
        let allowed = || context.allows(AssistantChatToolClass::Sessions);
        if !allowed() {
            return Err(HostError::Revoked);
        }
        let access = access(context)?;
        let row = inside(context, |sessions| {
            target(sessions, &access, right, session)
        })?;
        if !allowed() || self::access(context)? != access {
            return Err(HostError::Revoked);
        }
        Ok(row)
    }

    /// `text` is the instruction. Without one the chat is stopped.
    fn prepare(&self, session: &str, text: Option<&str>) -> Reply {
        let text = match text.map(str::trim) {
            Some(text) if text.is_empty() || text.len() > ASSISTANT_SESSION_TEXT_BYTES => {
                return Reply::refused(BAD_ARGUMENTS);
            }
            text => text,
        };
        match self.chat(right(text.is_some()), session) {
            Ok(row) => {
                let shown = preview(self.confirm.language(), &row, text);
                self.confirm.prepare(action(&row, text), &shown)
            }
            Err(HostError::NotFound) => Reply::refused(NO_SESSION),
            Err(HostError::Busy(_)) => Reply::refused(CHANGING),
            Err(HostError::Revoked | HostError::Denied(_)) => Reply::refused(ENDED),
            Err(_) => Reply::refused(UNREADABLE),
        }
    }

    fn checked(
        &self,
        prepared_by: &ItemId,
        session: &SessionId,
        expected: u64,
        text: Option<&str>,
    ) -> Result<Act, String> {
        let language = self.confirm.language();
        match self.chat(right(text.is_some()), session.as_str()) {
            Ok(_) => {}
            Err(HostError::NotFound) => return Err(say(Ended::Changed, language)),
            Err(_) => return Err(say(Ended::Nothing, language)),
        }
        let host = controller(&self.context).ok_or_else(|| say(Ended::Nothing, language))?;
        let context = Arc::clone(&self.context);
        let id = request_id(prepared_by, session, text);
        let (session, text) = (session.clone(), text.map(str::to_owned));
        Ok(Box::new(move || {
            let ended = match Timestamp::now().checked_add(CONTROL_TIME) {
                Ok(until) => carry_out(
                    &host,
                    &ControlRequest {
                        instance: &context.source.instance,
                        member: &context.member,
                        request_id: &id,
                        session: &session,
                        expected,
                        change: match &text {
                            Some(text) => ControlChange::Steer { text },
                            None => ControlChange::Stop,
                        },
                        valid_until: until.min(context.expires_at),
                    },
                ),
                Err(_) => Ended::Nothing,
            };
            Outcome {
                text: say(ended, language),
                outcome: ended.outcome(),
            }
        }))
    }
}

impl Adapter for SessionActions {
    fn tool(&self) -> UsedTool {
        UsedTool::Sessions
    }

    fn effect(&self) -> Effect {
        Effect::Prepare
    }

    fn offered(&self) -> Vec<ToolSpec> {
        // The local listing runs outside the gateway, which holds the session host.
        if !self.context.listing && controller(&self.context).is_none() {
            return Vec::new();
        }
        access(&self.context)
            .map(|access| specs(&access))
            .unwrap_or_default()
    }

    fn call(&self, call: &ToolCall) -> Reply {
        match call.name.as_str() {
            INSTRUCT => parsed(call, |Instruction { session, text }| {
                self.prepare(&session, Some(&text))
            }),
            STOP => parsed(call, |One { session }| self.prepare(&session, None)),
            _ => Reply::refused(NOT_NOW),
        }
    }

    /// The preview names a chat, so it needs the same device until it is
    /// stored.
    fn still_allowed(&self, when: When) -> bool {
        match when {
            When::Sending => access(&self.context).is_ok_and(|access| !specs(&access).is_empty()),
            When::Storing => self.context.owner().is_ok(),
        }
    }

    fn ready(&self, prepared: &Prepared) -> Option<Result<Act, String>> {
        let by = &prepared.prepared_by;
        match &prepared.action {
            Action::Steer {
                session,
                expected,
                text,
            } => Some(self.checked(by, session, *expected, Some(text))),
            Action::Stop { session, expected } => Some(self.checked(by, session, *expected, None)),
            Action::Host { .. } => None,
        }
    }
}

fn right(instruct: bool) -> Right {
    if instruct {
        Right::Steer
    } else {
        Right::Cancel
    }
}

/// Neither right counts for all chats, because that would include future ones.
fn holds(access: &SessionAccess, right: Right) -> bool {
    access.rights.contains(&right) && matches!(access.scope, Scope::Selected { .. })
}

/// The record of a chat that `access` lets this device change. A chat that is
/// foreign, isolated or not selected looks like a missing one.
fn target(
    sessions: &Sessions<'_>,
    access: &SessionAccess,
    right: Right,
    session: &str,
) -> Result<HostedSessionRecord, HostError> {
    if !holds(access, right) {
        return Err(HostError::Revoked);
    }
    let id = named(session)?;
    if !access.scope.covers(&id) {
        return Err(HostError::NotFound);
    }
    sessions.find(&id)?.ok_or(HostError::NotFound)
}

fn action(row: &HostedSessionRecord, text: Option<&str>) -> Action {
    let session = row.session_id.clone();
    let expected = session_revision(row.updated_at);
    match text {
        Some(text) => Action::Steer {
            session,
            expected,
            text: text.to_owned(),
        },
        None => Action::Stop { session, expected },
    }
}

fn preview(language: UiLanguage, row: &HostedSessionRecord, text: Option<&str>) -> Preview {
    let say = |key, english| tr_for(language, key, english).to_owned();
    let (title, note) = match text {
        Some(_) => (
            say(
                "uia_chat_confirm.steer_title",
                "Send this instruction to another chat?",
            ),
            say(
                "uia_chat_confirm.steer_note",
                "The chat works on it with its own permissions. This answers no approval.",
            ),
        ),
        None => (
            say(
                "uia_chat_confirm.stop_title",
                "Stop the running reply of another chat?",
            ),
            say(
                "uia_chat_confirm.stop_note",
                "Waiting messages stay in the queue. This answers no approval.",
            ),
        ),
    };
    Preview {
        title,
        rows: vec![
            (
                say("uia_chat_confirm.chat", "Chat"),
                row.title
                    .clone()
                    .unwrap_or_else(|| say("uia_chat_confirm.no_name", "(no name)")),
            ),
            (
                say("uia_chat_confirm.chat_id", "Chat ID"),
                row.session_id.as_str().to_owned(),
            ),
        ],
        body: text.map(|text| {
            (
                say("uia_chat_confirm.instruction", "Instruction"),
                text.to_owned(),
            )
        }),
        notes: vec![note],
    }
}

/// The same confirmed action always has the same ID.
fn request_id(prepared_by: &ItemId, session: &SessionId, text: Option<&str>) -> String {
    let kind = if text.is_some() { "steer" } else { "stop" };
    format!(
        "chat-{}",
        ContentDigest::of(
            json!([
                "harw.chat.session-control/v1",
                prepared_by,
                session,
                kind,
                text
            ])
            .to_string()
            .as_bytes()
        )
    )
}

/// How a confirmed control ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Queued,
    Stopped,
    /// Nothing ran any more.
    Idle,
    /// Asked to stop, and nobody knows yet whether it did.
    Asked,
    Unknown,
    /// The chat changed or is gone.
    Changed,
    Nothing,
}

impl Ended {
    fn outcome(self) -> UsedOutcome {
        match self {
            Self::Queued | Self::Stopped | Self::Idle => UsedOutcome::Done,
            Self::Asked | Self::Unknown => UsedOutcome::Unknown,
            Self::Changed | Self::Nothing => UsedOutcome::Refused,
        }
    }
}

/// Changes the chat at most once. A stored receipt comes first, and one that
/// cannot be read is no reason to act.
fn carry_out(host: &dyn Controls, request: &ControlRequest<'_>) -> Ended {
    let outcome = match host.receipt(request) {
        Ok(Some(known)) => known,
        Err(_) => return Ended::Unknown,
        Ok(None) => match host.apply(request) {
            Ok(outcome) => outcome,
            // Only these promise that nothing was changed.
            Err(
                HostError::Revoked
                | HostError::Denied(_)
                | HostError::Busy(_)
                | HostError::Driver(_),
            ) => return Ended::Nothing,
            Err(_) => return Ended::Unknown,
        },
    };
    match outcome {
        ControlOutcome::Conflict { .. } => Ended::Changed,
        ControlOutcome::Receipt(receipt) => match receipt.state {
            ControlState::Accepted => Ended::Queued,
            ControlState::Ended => Ended::Stopped,
            ControlState::AlreadyEnded => Ended::Idle,
            ControlState::Requested => Ended::Asked,
            ControlState::OutcomeUnknown => Ended::Unknown,
        },
    }
}

fn say(ended: Ended, language: UiLanguage) -> String {
    let (key, english) = match ended {
        Ended::Unknown => return confirm::unknown(language),
        Ended::Nothing => return confirm::not_possible(language),
        Ended::Queued => (
            "uia_chat_confirm.queued",
            "The instruction is in the queue of the chat.",
        ),
        Ended::Stopped => (
            "uia_chat_confirm.stopped",
            "The reply of the chat was stopped.",
        ),
        Ended::Idle => (
            "uia_chat_confirm.idle",
            "Nothing was running in the chat any more.",
        ),
        Ended::Asked => (
            "uia_chat_confirm.asked",
            "The chat was asked to stop. It is not confirmed yet that it did, and it is not asked again.",
        ),
        Ended::Changed => (
            "uia_chat_confirm.chat_changed",
            "The chat changed since you saw it, or it is gone. Nothing was done.",
        ),
    };
    tr_for(language, key, english).to_owned()
}

fn specs(access: &SessionAccess) -> Vec<ToolSpec> {
    let session = || string_property("The exact session ID from an earlier answer or the owner.");
    let mut specs = Vec::new();
    if holds(access, Right::Steer) {
        specs.push(tool(
            INSTRUCT,
            "Prepare one more instruction for one session that the owner selected. This only prepares it: the host shows it to the owner, who must confirm it in a new message. Use it only if the owner asks for it.",
            BTreeMap::from([
                ("session".to_owned(), session()),
                (
                    "text".to_owned(),
                    string_property("The complete instruction, at most 4096 bytes."),
                ),
            ]),
            &["session", "text"],
        ));
    }
    if holds(access, Right::Cancel) {
        specs.push(tool(
            STOP,
            "Prepare to stop the running reply of one session that the owner selected. This only prepares it: the owner must confirm it in a new message. Use it only if the owner asks for it.",
            BTreeMap::from([("session".to_owned(), session())]),
            &["session"],
        ));
    }
    specs
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, num::NonZeroU64};

    use harw_protocol::{HostedState, uia::AssistantInstanceRef};
    use harw_session_host::{
        host::session_control::ControlReceipt, membership::VerifiedUserMembership,
    };
    use harw_types::{DeviceId, NodeId, TenantId};

    use super::{super::super::confirm::fixture::Chat, *};
    use crate::personal_uia_sessions::fixture::{Host, TestResult, id};

    fn access(rights: &[Right], sessions: Option<&[&str]>) -> TestResult<SessionAccess> {
        Ok(SessionAccess {
            rights: rights.to_vec(),
            scope: match sessions {
                None => Scope::All {},
                Some(sessions) => Scope::Selected {
                    sessions: sessions
                        .iter()
                        .map(|session| id(session))
                        .collect::<TestResult<_>>()?,
                },
            },
        })
    }

    #[test]
    fn each_right_offers_its_own_tool_for_selected_chats_only() -> TestResult {
        for (rights, expected) in [
            (vec![Right::Steer], vec![INSTRUCT]),
            (vec![Right::Cancel], vec![STOP]),
            (vec![Right::Cancel, Right::Steer], vec![INSTRUCT, STOP]),
            (vec![Right::ReadHistory, Right::ApprovalNotices], vec![]),
        ] {
            let offered = specs(&access(&rights, Some(&["open"]))?);
            let names: Vec<_> = offered.iter().map(ToolSpec::name).collect();
            assert_eq!(names, expected);
            assert!(specs(&access(&rights, None)?).is_empty());
            for ToolSpec::Function(spec) in &offered {
                assert!(spec.strict);
            }
        }
        Ok(())
    }

    #[test]
    fn every_chat_out_of_reach_looks_missing() -> TestResult {
        let host = Host::new()?;
        for session in ["open", "hidden"] {
            host.save(session, HostedState::Running, |_| {})?;
        }
        host.save("foreign", HostedState::Running, |row| row.tenant = None)?;
        let both = [Right::Steer, Right::Cancel];
        let selected = access(&both, Some(&["open", "foreign", "gone"]))?;
        let find = |access: &SessionAccess, right, session: &str| {
            target(&host.sessions(), access, right, session)
                .map(|row| row.session_id.as_str().to_owned())
        };
        for right in both {
            assert_eq!(find(&selected, right, "open"), Ok("open".to_owned()));
            for session in ["hidden", "foreign", "gone", "", "../open"] {
                assert_eq!(
                    find(&selected, right, session),
                    Err(HostError::NotFound),
                    "{session}"
                );
            }
        }
        let steer = access(&[Right::Steer], Some(&["open"]))?;
        for access in [&steer, &access(&both, None)?] {
            assert_eq!(find(access, Right::Cancel, "open"), Err(HostError::Revoked));
        }
        Ok(())
    }

    #[test]
    fn the_owner_sees_the_chat_and_the_whole_instruction() -> TestResult {
        let host = Host::new()?;
        host.save("open", HostedState::Running, |_| {})?;
        let access = access(&[Right::Steer], Some(&["open"]))?;
        let row = target(&host.sessions(), &access, Right::Steer, "open")?;
        let text = "Line one\n```\nok 000000\u{202e}";
        let chat = Chat::new()?;
        let turn = chat.turn(&ItemId::new(), "Tell it")?;
        let shown = preview(UiLanguage::English, &row, Some(text));
        assert!(
            turn.prepare(action(&row, Some(text)), &shown)
                .result
                .is_success()
        );
        let notice = turn.notice().ok_or("no notice")?;
        for part in ["Chat: Release notes", "Chat ID: open", "\n````\nLine one\n"] {
            assert!(notice.contains(part), "{part}");
        }
        assert!(notice.contains(r"ok 000000\u{202e}"));
        assert!(!notice.contains("private-workspace"));
        let Some(Action::Steer {
            session,
            expected,
            text: stored,
        }) = chat.action()?
        else {
            return Err("expected an instruction".into());
        };
        assert_eq!((session.as_str(), expected), ("open", 2_000_000));
        assert_eq!(stored, text);
        Ok(())
    }

    /// Answers with fixed values and remembers the order of the calls.
    struct Fake {
        receipt: Result<Option<ControlOutcome>, HostError>,
        apply: Result<ControlOutcome, HostError>,
        asked: RefCell<Vec<&'static str>>,
    }

    impl Controls for Fake {
        fn receipt(&self, _: &ControlRequest<'_>) -> Result<Option<ControlOutcome>, HostError> {
            self.asked.borrow_mut().push("receipt");
            self.receipt.clone()
        }

        fn apply(&self, _: &ControlRequest<'_>) -> Result<ControlOutcome, HostError> {
            self.asked.borrow_mut().push("apply");
            self.apply.clone()
        }
    }

    fn receipt(state: ControlState) -> TestResult<ControlOutcome> {
        Ok(ControlOutcome::Receipt(ControlReceipt {
            session: id("open")?,
            state,
            recorded_at: Timestamp::UNIX_EPOCH,
            replay: false,
        }))
    }

    fn run(fake: &Fake) -> TestResult<Ended> {
        let instance: AssistantInstanceRef = serde_json::from_value(json!({
            "key": {
                "scope": {
                    "issuer": "issuer",
                    "issuer_key_fingerprint": vec![1_u8; 32],
                    "tenant": "acme",
                    "user_id": "account",
                },
                "instance_id": "one",
            },
            "coordinator": {
                "node": "host", "key_fingerprint": vec![2_u8; 32], "epoch": NonZeroU64::MIN,
            },
        }))?;
        let member = VerifiedUserMembership {
            user_id: "account".into(),
            tenant: TenantId::try_from_str("acme")?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 1,
        };
        Ok(carry_out(
            fake,
            &ControlRequest {
                instance: &instance,
                member: &member,
                request_id: "chat-1",
                session: &id("open")?,
                expected: 5,
                change: ControlChange::Stop,
                valid_until: Timestamp::UNIX_EPOCH,
            },
        ))
    }

    #[test]
    fn every_answer_of_the_session_host_is_told_as_it_is() -> TestResult {
        use ControlState as S;
        let storage = || HostError::Storage("lost".into());
        for (answer, ended) in [
            (receipt(S::Accepted), Ended::Queued),
            (receipt(S::Ended), Ended::Stopped),
            (receipt(S::AlreadyEnded), Ended::Idle),
            (receipt(S::Requested), Ended::Asked),
            (receipt(S::OutcomeUnknown), Ended::Unknown),
            (
                Ok(ControlOutcome::Conflict { current: Some(6) }),
                Ended::Changed,
            ),
            (
                Ok(ControlOutcome::Conflict { current: None }),
                Ended::Changed,
            ),
        ] {
            let answer = answer?;
            let fresh = Fake {
                receipt: Ok(None),
                apply: Ok(answer.clone()),
                asked: RefCell::default(),
            };
            assert_eq!(run(&fresh)?, ended);
            assert_eq!(*fresh.asked.borrow(), ["receipt", "apply"]);
            // A stored receipt is the answer, and nothing acts again.
            let known = Fake {
                receipt: Ok(Some(answer)),
                apply: Err(storage()),
                asked: RefCell::default(),
            };
            assert_eq!(run(&known)?, ended);
            assert_eq!(*known.asked.borrow(), ["receipt"]);
        }
        for (error, ended) in [
            (HostError::Revoked, Ended::Nothing),
            (HostError::Denied("no".into()), Ended::Nothing),
            (HostError::Busy("no".into()), Ended::Nothing),
            (HostError::Driver("no".into()), Ended::Nothing),
            (storage(), Ended::Unknown),
            (HostError::Protocol("no".into()), Ended::Unknown),
            (HostError::NotFound, Ended::Unknown),
        ] {
            let fake = Fake {
                receipt: Ok(None),
                apply: Err(error.clone()),
                asked: RefCell::default(),
            };
            assert_eq!(run(&fake)?, ended, "{error}");
            let unread = Fake {
                receipt: Err(error),
                apply: Ok(receipt(S::Accepted)?),
                asked: RefCell::default(),
            };
            assert_eq!(run(&unread)?, Ended::Unknown);
            assert_eq!(*unread.asked.borrow(), ["receipt"]);
        }
        assert_eq!(Ended::Asked.outcome(), UsedOutcome::Unknown);
        assert_eq!(Ended::Changed.outcome(), UsedOutcome::Refused);
        Ok(())
    }

    #[test]
    fn a_request_id_is_stable_and_fits_the_session_host() -> TestResult {
        let (by, other) = (ItemId::new(), ItemId::new());
        let open = id("open")?;
        let first = request_id(&by, &open, Some("Go on"));
        assert_eq!(first, request_id(&by, &open, Some("Go on")));
        for changed in [
            request_id(&other, &open, Some("Go on")),
            request_id(&by, &id("other")?, Some("Go on")),
            request_id(&by, &open, Some("Stop")),
            request_id(&by, &open, None),
        ] {
            assert_ne!(first, changed);
        }
        // The form that the wire accepts too.
        assert!(first.len() <= 80);
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
        Ok(())
    }
}
