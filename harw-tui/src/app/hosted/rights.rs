//! `/agent grants` and `/agent revoke <id> [reason]` on a hosted attachment.
//!
//! Both are ordinary commands that the host runs at the running session. This
//! side checks the line, reads the typed answer of the host and shows it in the
//! language of the interface. It can show temporary rights and take them back,
//! never give, extend or approve one, and it never repeats a command.

use harw_config::UiLanguage;
use harw_protocol::session_wire::{CommandEffect, CommandRunResult, refusal_codes};
use serde_json::Value;

use super::*;

/// What a line asks about the temporary rights of the chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RightsRequest {
    Show,
    /// Take a right back or refuse an open request.
    Revoke,
}

impl RightsRequest {
    /// `None` for every other line, also for the other forms of `/agent`.
    pub(crate) fn of(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        match (words.next()?, words.next()?) {
            ("/agent", "grants") => Some(Self::Show),
            ("/agent", "revoke") => Some(Self::Revoke),
            _ => None,
        }
    }
}

/// What the user is told. Untranslated, because the driver has no language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RightsNote {
    NotConnected,
    Usage,
    /// This connection has no control; nothing was sent.
    NeedsControl,
    /// The host answered that control is missing.
    RefusedControl,
    /// An older host, or one that does not serve these commands.
    Unsupported,
    /// The same for a foreign, an ended and an unknown ID.
    NoSuchRight,
    /// Not the same as a loaded chat without temporary rights.
    NotLoaded,
    Shown(ShownRights),
    /// A right or request was ended, and this many workers were stopped.
    Ended(u64),
    /// The host's own words.
    Host(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShownRights {
    rights: Vec<ShownRight>,
    requests: Vec<ShownRequest>,
}

/// A limit that is `None` lasts until the run ends, which is not 0.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ShownRight {
    id: String,
    receiver: String,
    receiver_role: String,
    tools: Vec<String>,
    permissions: Vec<String>,
    hosts: Vec<String>,
    targets: Vec<String>,
    /// Empty: any worker the receiver may start.
    workers: Vec<String>,
    uses_left: Option<u64>,
    seconds_left: Option<u64>,
    in_transit: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShownRequest {
    id: String,
    session: String,
    role: String,
    asked: bool,
    target: String,
    tools: Vec<String>,
    permissions: Vec<String>,
}

impl RightsNote {
    /// Reads the answer of the host. Data this client cannot read completely
    /// leaves the host's own text.
    pub(crate) fn answer(request: RightsRequest, result: CommandRunResult) -> Self {
        if !result.ok || result.effect == CommandEffect::Refused {
            return match (request, result.reason_code.as_deref()) {
                (
                    _,
                    Some(
                        "verb_not_remote"
                        | "not_remote"
                        | "unknown_command"
                        | refusal_codes::NOT_AVAILABLE,
                    ),
                ) => Self::Unsupported,
                (RightsRequest::Revoke, Some("missing_cap" | "tier_too_low")) => {
                    Self::RefusedControl
                }
                (RightsRequest::Revoke, Some(refusal_codes::OP_FAILED)) => Self::NoSuchRight,
                _ => Self::Host(result.text),
            };
        }
        result
            .data
            .as_ref()
            .and_then(|data| Self::read(request, data))
            .unwrap_or(Self::Host(result.text))
    }

    fn read(request: RightsRequest, data: &Value) -> Option<Self> {
        if data.get("v")?.as_u64()? != 1 {
            return None;
        }
        if request == RightsRequest::Revoke {
            return data.get("cancelled")?.as_u64().map(Self::Ended);
        }
        if !flag(data, "loaded")? {
            return Some(Self::NotLoaded);
        }
        Some(Self::Shown(ShownRights {
            rights: rows(data, "rights", ShownRight::read)?,
            requests: rows(data, "requests", ShownRequest::read)?,
        }))
    }

    fn lines(&self, language: UiLanguage) -> Vec<String> {
        let (key, english) = match self {
            Self::NotConnected => (
                "dialogs.session_not_connected",
                "Connect to a hosted chat first.",
            ),
            Self::Usage => (
                "hosted_rights.usage",
                "Use /agent grants or /agent revoke <id> [reason].",
            ),
            Self::NeedsControl => (
                "hosted_rights.needs_control",
                "This connection may not take rights back; that needs the right to control the chat. Nothing was sent.",
            ),
            Self::RefusedControl => (
                "hosted_rights.refused_control",
                "The host refused this: taking rights back needs the right to control the chat. Nothing was changed.",
            ),
            Self::Unsupported => (
                "hosted_rights.unsupported",
                "This host is too old to show or take back temporary rights, or does not offer it. Nothing was changed.",
            ),
            Self::NoSuchRight => (
                "hosted_rights.no_such",
                "There is no active temporary right and no open request with this ID in this chat.",
            ),
            Self::NotLoaded => (
                "hosted_rights.not_loaded",
                "This chat is not loaded on the host right now. Temporary rights exist only in a loaded chat.",
            ),
            Self::Shown(shown) => return shown.lines(language),
            Self::Ended(count) => {
                return vec![tr_args_for(
                    language,
                    "hosted_rights.ended",
                    "Ended. Workers stopped: {count}.",
                    &[("count", &count.to_string())],
                )];
            }
            Self::Host(text) => return text.lines().map(sanitize_inline).collect(),
        };
        vec![tr_for(language, key, english).to_owned()]
    }
}

impl ShownRights {
    fn lines(&self, language: UiLanguage) -> Vec<String> {
        if self.rights.is_empty() && self.requests.is_empty() {
            return vec![
                tr_for(
                    language,
                    "hosted_rights.none",
                    "No temporary rights and no open requests.",
                )
                .to_owned(),
            ];
        }
        let mut lines = Vec::new();
        if !self.rights.is_empty() {
            lines.push(tr_args_for(
                language,
                "hosted_rights.rights",
                "Temporary rights: {count}",
                &[("count", &self.rights.len().to_string())],
            ));
        }
        for right in &self.rights {
            lines.push(right.head(language));
            lines.push(format!("  {}", right.details(language)));
        }
        if !self.requests.is_empty() {
            lines.push(tr_args_for(
                language,
                "hosted_rights.requests",
                "Open requests: {count}",
                &[("count", &self.requests.len().to_string())],
            ));
        }
        lines.extend(self.requests.iter().map(|request| request.line(language)));
        lines.push(
            tr_for(
                language,
                "hosted_rights.take_back",
                "Take back or refuse: /agent revoke <id> [reason]",
            )
            .to_owned(),
        );
        lines
    }
}

impl ShownRight {
    fn read(row: &Value) -> Option<Self> {
        Some(Self {
            id: word(row, "id")?,
            receiver: word(row, "receiver")?,
            receiver_role: word(row, "receiver_role")?,
            tools: words(row, "tools")?,
            permissions: words(row, "permissions")?,
            hosts: words(row, "hosts")?,
            targets: words(row, "targets")?,
            workers: words(row, "workers")?,
            uses_left: limit(row, "uses_left")?,
            seconds_left: limit(row, "seconds_left")?,
            in_transit: flag(row, "in_transit")?,
        })
    }

    /// ID, limits and receiver. A missing limit stands in words, never as 0.
    fn head(&self, language: UiLanguage) -> String {
        let time = self.seconds_left.map_or_else(
            || {
                tr_for(
                    language,
                    "agents.grant_until_run_ends",
                    "until the run ends",
                )
                .to_owned()
            },
            |seconds| {
                tr_args_for(
                    language,
                    "agents.grant_minutes_left",
                    "{minutes} min left",
                    &[("minutes", &seconds.div_ceil(60).to_string())],
                )
            },
        );
        let starts = self.uses_left.map_or_else(
            || tr_for(language, "agents.grant_any_starts", "any number of starts").to_owned(),
            |count| {
                tr_args_for(
                    language,
                    "agents.grant_starts_left",
                    "starts left: {count}",
                    &[("count", &count.to_string())],
                )
            },
        );
        let id = sanitize_inline(&self.id);
        let role = sanitize_inline(&self.receiver_role);
        let args = [
            ("id", id.as_str()),
            ("role", role.as_str()),
            ("time", time.as_str()),
            ("starts", starts.as_str()),
        ];
        let head = if self.in_transit {
            tr_args_for(
                language,
                "agents.grant_passed_through",
                "Temporary right {id}, only passed through to {role}: {time}, {starts}",
                &args,
            )
        } else {
            tr_args_for(
                language,
                "agents.grant_head",
                "Temporary right {id}: {time}, {starts}",
                &args,
            )
        };
        let receiver = tr_args_for(
            language,
            "hosted_rights.receiver",
            "for {role} ({agent})",
            &[("role", &role), ("agent", &sanitize_inline(&self.receiver))],
        );
        format!("{head} · {receiver}")
    }

    /// What the right covers. Empty lists are left out, except for the workers:
    /// there it means any worker the receiver may start.
    fn details(&self, language: UiLanguage) -> String {
        let workers = named(
            language,
            "agents.grant_workers",
            "workers: {names}",
            &self.workers,
        )
        .unwrap_or_else(|| {
            tr_for(
                language,
                "agents.grant_any_worker",
                "any worker it may start",
            )
            .to_owned()
        });
        [
            Some(workers),
            named(
                language,
                "agents.grant_new_workers",
                "newly allowed workers: {names}",
                &self.targets,
            ),
            tools(language, &self.tools),
            permissions(language, &self.permissions),
            named(
                language,
                "agents.grant_hosts",
                "hosts: {names}",
                &self.hosts,
            ),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

impl ShownRequest {
    fn read(row: &Value) -> Option<Self> {
        Some(Self {
            id: word(row, "id")?,
            session: word(row, "session")?,
            role: word(row, "role")?,
            asked: flag(row, "asked")?,
            target: word(row, "target")?,
            tools: words(row, "tools")?,
            permissions: words(row, "permissions")?,
        })
    }

    fn line(&self, language: UiLanguage) -> String {
        let id = sanitize_inline(&self.id);
        let target = sanitize_inline(&self.target);
        let args = [("id", id.as_str()), ("target", target.as_str())];
        let head = if self.asked {
            tr_args_for(
                language,
                "agents.right_request_asked",
                "Asks for a temporary right ({id}): {target}",
                &args,
            )
        } else {
            tr_args_for(
                language,
                "agents.right_request_noted",
                "Missing right noted ({id}): {target}",
                &args,
            )
        };
        let sender = tr_args_for(
            language,
            "hosted_rights.requested_by",
            "from {role} ({agent})",
            &[
                ("role", &sanitize_inline(&self.role)),
                ("agent", &sanitize_inline(&self.session)),
            ],
        );
        [
            Some(head),
            Some(sender),
            tools(language, &self.tools),
            permissions(language, &self.permissions),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

/// `{names}` in the message, separated by commas; `None` without a name. Each
/// name is made safe first, so that none can make a line of its own.
fn named(language: UiLanguage, key: &str, english: &str, names: &[String]) -> Option<String> {
    let names = names
        .iter()
        .map(|name| sanitize_inline(name))
        .collect::<Vec<_>>()
        .join(", ");
    (!names.is_empty()).then(|| tr_args_for(language, key, english, &[("names", &names)]))
}

fn tools(language: UiLanguage, names: &[String]) -> Option<String> {
    named(language, "agents.grant_tools", "tools: {names}", names)
}

fn permissions(language: UiLanguage, names: &[String]) -> Option<String> {
    named(
        language,
        "agents.grant_permissions",
        "permissions: {names}",
        names,
    )
}

fn rows<T>(data: &Value, key: &str, read: fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    data.get(key)?.as_array()?.iter().map(read).collect()
}

fn word(row: &Value, key: &str) -> Option<String> {
    row.get(key)?.as_str().map(str::to_owned)
}

fn words(row: &Value, key: &str) -> Option<Vec<String>> {
    row.get(key)?
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

fn flag(row: &Value, key: &str) -> Option<bool> {
    row.get(key)?.as_bool()
}

/// The inner `None` is an explicit null: no limit. A limit that is missing or
/// of another type makes the row unreadable.
fn limit(row: &Value, key: &str) -> Option<Option<u64>> {
    match row.get(key)? {
        Value::Null => Some(None),
        value => value.as_u64().map(Some),
    }
}

impl View {
    /// The command to send, or why nothing is sent. The host checks the rights
    /// of the connection again.
    fn rights_action(&self, line: &str) -> Result<Action, RightsNote> {
        let target = self
            .target
            .clone()
            .filter(|_| self.connection == "connected")
            .ok_or(RightsNote::NotConnected)?;
        let argument = line.split_whitespace().nth(2);
        match (RightsRequest::of(line), argument) {
            (Some(RightsRequest::Show), None) => {}
            (Some(RightsRequest::Revoke), Some(_)) if self.caps.control => {}
            (Some(RightsRequest::Revoke), Some(_)) => return Err(RightsNote::NeedsControl),
            _ => return Err(RightsNote::Usage),
        }
        Ok(Action::Command(target, line.to_owned()))
    }

    pub(super) fn rights_command(&mut self, app: &mut ChatApp, driver: &Driver, line: &str) {
        match self.rights_action(line) {
            Ok(action) => {
                self.send(app, driver, action);
            }
            Err(note) => self.rights_note(app, &note),
        }
    }

    pub(super) fn rights_note(&self, app: &mut ChatApp, note: &RightsNote) {
        for line in note.lines(app.language) {
            Self::notice(app, &line);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_support::{TestError, TestResult};

    /// A view on a connected chat with `caps`.
    fn opened(caps: ClientCaps) -> (View, ChatApp, AttachmentRef) {
        let visit = Visit::new();
        let target = AttachmentRef::for_test(visit.clone(), SessionId::from_str("chat"));
        let mut view = View::new("local".into(), visit);
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        view.apply(&mut app, DriverEvent::Connection("connected"));
        view.caps = caps;
        (view, app, target)
    }

    fn system_lines(app: &ChatApp) -> Vec<String> {
        app.session_ui
            .export_entries
            .iter()
            .filter_map(|entry| match entry {
                ExportEntry::System(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn done(text: &str, data: Option<Value>) -> CommandRunResult {
        CommandRunResult {
            ok: true,
            text: text.to_owned(),
            data,
            effect: CommandEffect::Applied,
            reason_code: None,
            stepup: None,
        }
    }

    fn refused(code: &str) -> CommandRunResult {
        CommandRunResult {
            ok: false,
            text: "host text".to_owned(),
            data: None,
            effect: CommandEffect::Refused,
            reason_code: Some(code.to_owned()),
            stepup: None,
        }
    }

    fn view_data(role: &str) -> Value {
        json!({
            "v": 1,
            "loaded": true,
            "rights": [{
                "id": "right-1",
                "receiver": "child-1",
                "receiver_role": role,
                "tools": ["fs.write"],
                "permissions": ["WriteWorkspace"],
                "hosts": [],
                "targets": [],
                "workers": [],
                "uses_left": 3,
                "seconds_left": 61,
                "in_transit": false,
            }],
            "requests": [{
                "id": "request-2",
                "session": "child-2",
                "role": "lead",
                "asked": true,
                "target": "coder",
                "tools": [],
                "permissions": ["ExecuteProcess"],
            }],
        })
    }

    fn shown(data: Value) -> RightsNote {
        RightsNote::answer(RightsRequest::Show, done("host text", Some(data)))
    }

    #[test]
    fn only_the_two_forms_are_about_rights() {
        for (line, expected) in [
            ("/agent grants", Some(RightsRequest::Show)),
            ("  /agent   grants x", Some(RightsRequest::Show)),
            ("/agent revoke", Some(RightsRequest::Revoke)),
            (
                "/agent revoke right-1 too wide",
                Some(RightsRequest::Revoke),
            ),
            ("/agent", None),
            ("/agent list", None),
            ("/agent stop grants", None),
            ("/agent grant x", None),
            ("/agents grants", None),
            ("grants", None),
            ("", None),
        ] {
            assert_eq!(RightsRequest::of(line), expected, "{line}");
        }
    }

    #[test]
    fn a_line_is_sent_unchanged_or_not_at_all() {
        let (mut view, _app, target) = opened(ClientCaps::OPERATE);
        let sent = |view: &View, line: &str| {
            matches!(
                view.rights_action(line),
                Ok(Action::Command(reference, text)) if reference.same(&target) && text == line
            )
        };
        let revoke = "/agent revoke right-1 too  wide";
        assert!(sent(&view, "/agent grants"));
        assert_eq!(
            view.rights_action(revoke).err(),
            Some(RightsNote::NeedsControl)
        );
        for line in ["/agent grants x", "/agent revoke"] {
            assert_eq!(view.rights_action(line).err(), Some(RightsNote::Usage));
        }

        view.caps = ClientCaps::ALL;
        assert!(sent(&view, revoke));

        view.connection = "disconnected";
        assert_eq!(
            view.rights_action("/agent grants").err(),
            Some(RightsNote::NotConnected)
        );
    }

    #[test]
    fn a_refusal_says_why_in_the_words_of_this_client() {
        for code in [
            "verb_not_remote",
            "not_remote",
            "unknown_command",
            refusal_codes::NOT_AVAILABLE,
        ] {
            for request in [RightsRequest::Show, RightsRequest::Revoke] {
                assert_eq!(
                    RightsNote::answer(request, refused(code)),
                    RightsNote::Unsupported,
                    "{code}"
                );
            }
        }
        for code in ["missing_cap", "tier_too_low"] {
            assert_eq!(
                RightsNote::answer(RightsRequest::Revoke, refused(code)),
                RightsNote::RefusedControl
            );
            assert_eq!(
                RightsNote::answer(RightsRequest::Show, refused(code)),
                RightsNote::Host("host text".into())
            );
        }
        assert_eq!(
            RightsNote::answer(RightsRequest::Revoke, refused(refusal_codes::OP_FAILED)),
            RightsNote::NoSuchRight
        );
    }

    #[test]
    fn rights_and_requests_are_shown_with_their_ids() {
        assert_eq!(
            shown(view_data("lead")).lines(UiLanguage::English),
            [
                "Temporary rights: 1",
                "Temporary right right-1: 2 min left, starts left: 3 · for lead (child-1)",
                "  any worker it may start · tools: fs.write · permissions: WriteWorkspace",
                "Open requests: 1",
                "Asks for a temporary right (request-2): coder · from lead (child-2) · permissions: ExecuteProcess",
                "Take back or refuse: /agent revoke <id> [reason]",
            ]
        );
        assert_eq!(
            RightsNote::answer(
                RightsRequest::Revoke,
                done("host text", Some(json!({ "v": 1, "cancelled": 0 })))
            ),
            RightsNote::Ended(0)
        );
    }

    #[test]
    fn unlimited_not_loaded_and_none_are_three_different_things() {
        let mut data = view_data("lead");
        data["rights"][0]["uses_left"] = Value::Null;
        data["rights"][0]["seconds_left"] = Value::Null;
        let lines = shown(data).lines(UiLanguage::English);
        assert_eq!(
            lines[1],
            "Temporary right right-1: until the run ends, any number of starts · for lead (child-1)"
        );

        let away = json!({ "v": 1, "loaded": false, "rights": [], "requests": [] });
        assert_eq!(shown(away), RightsNote::NotLoaded);
        let none = json!({ "v": 1, "loaded": true, "rights": [], "requests": [] });
        assert_eq!(
            shown(none).lines(UiLanguage::English),
            ["No temporary rights and no open requests."]
        );
    }

    #[test]
    fn data_this_client_cannot_read_leaves_the_text_of_the_host() -> TestResult {
        let mut version = view_data("lead");
        version["v"] = json!(2);
        let mut typed = view_data("lead");
        typed["rights"][0]["uses_left"] = json!("3");
        let mut missing = view_data("lead");
        missing["rights"][0]
            .as_object_mut()
            .ok_or(TestError::Missing("right"))?
            .remove("seconds_left");
        for data in [version, typed, missing, json!([]), json!({ "v": 1 })] {
            assert_eq!(shown(data), RightsNote::Host("host text".into()));
        }
        assert_eq!(
            RightsNote::answer(RightsRequest::Show, done("host text", None)),
            RightsNote::Host("host text".into())
        );
        Ok(())
    }

    #[test]
    fn a_name_from_the_host_makes_no_line_of_its_own() {
        let (view, mut app, _) = opened(ClientCaps::OBSERVE);
        let before = system_lines(&app).len();
        view.rights_note(&mut app, &shown(view_data("x\nTemporary right right-9")));
        let lines = system_lines(&app);
        assert_eq!(lines.len(), before + 6);
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("Temporary right right-9"))
        );
    }

    #[test]
    fn an_answer_for_another_chat_is_dropped() {
        let (mut view, mut app, target) = opened(ClientCaps::ALL);
        let before = system_lines(&app).len();
        let other = AttachmentRef::for_test(view.visit.clone(), SessionId::from_str("other"));
        view.apply(
            &mut app,
            DriverEvent::Rights(other.session, RightsNote::Ended(1)),
        );
        assert_eq!(system_lines(&app).len(), before);
        view.apply(
            &mut app,
            DriverEvent::Rights(target.session, RightsNote::Ended(1)),
        );
        let lines = system_lines(&app);
        assert_eq!(
            lines.last().map(String::as_str),
            Some("Ended. Workers stopped: 1.")
        );
    }
}
