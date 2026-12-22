//! `/rename`, `/fork` and `/export` on a hosted attachment.
//!
//! The driver sends the changes and reads the transcript; this side parses the
//! commands, translates what the driver reports and writes an export. An export
//! always comes from the complete transcript of the host, never from the
//! displayed tail, and nothing is written when that transcript has a gap.

use harw_config::UiLanguage;
use harw_protocol::items::UserMessageItem;
use harw_protocol::session_wire::DISPLAYED_FORK_MAX_ROWS;

use crate::app::session_export::ExportRequest;
use crate::export::{ExportMeta, render_json, render_markdown, write_export_path};
use crate::sanitize::sanitize_display;

use super::*;

/// Characters of an own message in the `/fork` list.
const PREVIEW_CHARS: usize = 60;

/// What the driver reports about a rename, a fork or reading the transcript.
/// Untranslated, because the driver has no language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionNote {
    /// The host cannot rename or fork on this connection.
    Unsupported,
    /// The host did not answer whether it can.
    Unasked,
    ReadOnly,
    Running,
    /// The transcript is already being read.
    Busy,
    Reading,
    /// The transcript changed meanwhile or is incomplete.
    Gap,
    TooLarge,
    ReadFailed(String),
    Stopped,
    Renamed(String),
    ForkNothing,
    ForkTooLong,
    /// A message has no proof the host would accept.
    ForkUnverified,
    Forked(SessionId),
    ForkNotOpen(SessionId),
}

impl SessionNote {
    pub(crate) fn text(&self, language: UiLanguage) -> String {
        let (key, english) = match self {
            Self::Unsupported => (
                "dialogs.session_unsupported",
                "This host does not offer renaming or copying chats on this connection. Nothing was sent.",
            ),
            Self::Unasked => (
                "dialogs.session_unasked",
                "The host did not answer whether it allows this. Nothing was sent. Try again.",
            ),
            Self::ReadOnly => (
                "dialogs.session_read_only",
                "This connection may only read the chat.",
            ),
            Self::Running => (
                "dialogs.session_running",
                "A turn is running. Try again when it has ended.",
            ),
            Self::Busy => (
                "dialogs.session_busy",
                "The transcript is already being read. Wait until that has ended.",
            ),
            Self::Reading => (
                "dialogs.session_reading",
                "Reading the complete transcript…",
            ),
            Self::Gap => (
                "dialogs.session_gap",
                "The transcript changed or is incomplete. Nothing was written or copied.",
            ),
            Self::TooLarge => (
                "dialogs.session_too_large",
                "The transcript is larger than 64 MiB. Nothing was written or copied.",
            ),
            Self::Stopped => (
                "dialogs.session_stopped",
                "Reading the transcript was stopped. Nothing was written or copied.",
            ),
            Self::ForkNothing => (
                "dialogs.session_fork_nothing",
                "There is no message to copy before this point.",
            ),
            Self::ForkUnverified => (
                "dialogs.session_fork_unverified",
                "A message cannot be checked for the copy, for example one with a linked image. Nothing was sent.",
            ),
            Self::ReadFailed(error) => {
                return tr_args_for(
                    language,
                    "dialogs.session_read_failed",
                    "Could not read the transcript: {error}. Nothing was written or copied.",
                    &[("error", &sanitize_inline(error))],
                );
            }
            Self::Renamed(title) => {
                return tr_args_for(
                    language,
                    "dialogs.session_renamed",
                    "Chat renamed: {title}",
                    &[("title", &sanitize_inline(title))],
                );
            }
            Self::ForkTooLong => {
                return tr_args_for(
                    language,
                    "dialogs.session_fork_too_long",
                    "A copy can hold at most {limit} messages. Use /fork <n> to copy fewer.",
                    &[("limit", &DISPLAYED_FORK_MAX_ROWS.to_string())],
                );
            }
            Self::Forked(id) => {
                return tr_args_for(
                    language,
                    "dialogs.session_forked",
                    "This is the copy {id}. The original chat is unchanged.",
                    &[("id", &sanitize_inline(id.as_str()))],
                );
            }
            Self::ForkNotOpen(id) => {
                return tr_args_for(
                    language,
                    "dialogs.session_fork_not_open",
                    "The copy {id} was created but could not be opened. Find it with /sessions.",
                    &[("id", &sanitize_inline(id.as_str()))],
                );
            }
        };
        tr_for(language, key, english).to_owned()
    }
}

/// The title of `/rename`, on one line.
fn parse_title(argument: &str) -> Option<&str> {
    let title = argument.trim();
    (!title.is_empty() && !title.chars().any(char::is_control)).then_some(title)
}

#[derive(Debug, PartialEq, Eq)]
enum ForkCommand {
    Whole,
    List,
    /// Before the own message with this number, counted from 1.
    Before(usize),
}

impl ForkCommand {
    fn parse(argument: &str) -> Option<Self> {
        match argument.trim() {
            "" => Some(Self::Whole),
            "list" => Some(Self::List),
            number => number
                .parse::<usize>()
                .ok()
                .filter(|number| *number > 0)
                .map(Self::Before),
        }
    }
}

/// Reads the flags of `/export`. Unlike the local command there is no second
/// dispatch that would report a mistake, so every one refuses the whole line.
fn parse_export(argument: &str) -> Option<ExportRequest> {
    let mut request = ExportRequest {
        format: ExportOutputFormat::Markdown,
        include_tool_calls: true,
        include_reasoning_summary: false,
        path: None,
        max_chars: None,
    };
    let mut tokens = crate::input::tokenize(argument).ok()?.into_iter();
    while let Some(flag) = tokens.next() {
        let mut value = || {
            tokens
                .next()
                .filter(|value| !value.is_empty() && !value.starts_with("--"))
        };
        match flag.as_str() {
            "--tools" => request.include_tool_calls = true,
            "--no-tools" => request.include_tool_calls = false,
            "--reasoning-summary" => request.include_reasoning_summary = true,
            "--format" => {
                request.format = match value()?.as_str() {
                    "md" | "markdown" => ExportOutputFormat::Markdown,
                    "json" => ExportOutputFormat::Json,
                    _ => return None,
                };
            }
            "--datei" => request.path = Some(value()?),
            "--max-chars" => {
                let limit = value()?.parse::<usize>().ok().filter(|limit| *limit > 0)?;
                request.max_chars = Some(limit);
            }
            _ => return None,
        }
    }
    Some(request)
}

/// The entries of an export, with the same content as a resumed local session.
/// Of the reasoning only the summary is taken. A compaction can keep a result
/// without its call, which then has no tool name.
fn export_entries(items: &[TurnItem]) -> Vec<ExportEntry> {
    let mut entries = Vec::with_capacity(items.len());
    let mut calls: HashMap<&harw_types::ToolCallId, &str> = HashMap::new();
    for item in items {
        entries.push(match item {
            TurnItem::UserMessage(message) => {
                let mut text = visible_message_text(&message.content);
                for file in &message.files {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("[{}]", sanitize_inline(&file.name)));
                }
                ExportEntry::User(text)
            }
            TurnItem::AssistantMessage(message) => {
                ExportEntry::Assistant(visible_message_text(&message.content))
            }
            TurnItem::ToolCall(call) => {
                calls.insert(&call.call_id, &call.tool_name);
                export_tool_call_entry(&call.call_id, &call.tool_name, call.arguments.clone())
            }
            TurnItem::ToolResult(result) => export_tool_result_entry(
                &result.call_id,
                calls.get(&result.call_id).map(|name| (*name).to_owned()),
                &result.result,
                result.duration_ms,
                Some(result.trust),
            ),
            TurnItem::Reasoning(reasoning) => {
                let summary = reasoning.summary_text.join("\n\n");
                if summary.trim().is_empty() {
                    continue;
                }
                ExportEntry::Reasoning(summary)
            }
            TurnItem::BackgroundResult(notice) => {
                if !notice.result.is_valid() {
                    continue;
                }
                ExportEntry::Notice(sanitize_display(notice.result.body()))
            }
            TurnItem::Error(error) => ExportEntry::Error(ExportErrorEntry {
                code: Some(String::from(if error.retryable {
                    "retryable"
                } else {
                    "error"
                })),
                message: error.message.clone(),
                details: Some(serde_json::json!({ "retryable": error.retryable })),
                agent: None,
            }),
        });
    }
    entries
}

/// Writes the export next to an existing file, never over it, and returns the
/// message about it.
fn write_export(
    app: &ChatApp,
    session: &SessionId,
    request: &ExportRequest,
    items: &[TurnItem],
) -> String {
    let model = match app.live_model() {
        (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
        (_, model) => model,
    };
    let meta = ExportMeta {
        title: app.session_title().map(str::to_owned),
        session_id: session.as_str().to_owned(),
        started_at: None,
        cwd: None,
        model,
    };
    let options = ExportOptions {
        include_tool_calls: request.include_tool_calls,
        include_reasoning: request.include_reasoning_summary,
        max_chars: request.max_chars,
        ..ExportOptions::default()
    };
    let entries = export_entries(items);
    let written = crate::i18n::with_language(app.language, || {
        let content = match request.format {
            ExportOutputFormat::Markdown => render_markdown(&meta, &entries, &options),
            ExportOutputFormat::Json => render_json(&meta, &entries, &options),
        };
        let target = match request.path.as_deref() {
            Some(path) => export_capture::export_target_path(path, request.format),
            None => export_capture::default_export_target(request.format),
        };
        write_export_path(&target, &content).map_err(|error| error.to_string())
    });
    match written {
        Ok(path) => tr_args_for(
            app.language,
            "app_notices.export_saved",
            "Export saved: {path}",
            &[("path", &path.display().to_string())],
        ),
        Err(error) => tr_args_for(
            app.language,
            "app_notices.export_failed",
            "Export failed: {error}",
            &[("error", &error)],
        ),
    }
}

/// One line that identifies an own message in the `/fork` list.
pub(super) fn message_preview(message: &UserMessageItem) -> String {
    let text = visible_message_text(&message.content);
    let line = sanitize_inline(&crate::assistant_instruction::shown(
        crate::i18n::current_language(),
        &text,
    ));
    let mut chars = line.trim().chars();
    let mut preview: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

impl View {
    /// The connected chat, or a notice why the command cannot run.
    fn session_target(&self, app: &mut ChatApp, granted: bool) -> Option<AttachmentRef> {
        let target = self
            .target
            .clone()
            .filter(|_| self.connection == "connected");
        if target.is_none() {
            let text = tr_for(
                app.language,
                "dialogs.session_not_connected",
                "Connect to a hosted chat first.",
            );
            Self::notice(app, text);
        } else if !granted {
            self.session_note(app, &SessionNote::ReadOnly);
            return None;
        }
        target
    }

    pub(super) fn session_note(&self, app: &mut ChatApp, note: &SessionNote) {
        Self::notice(app, &note.text(app.language));
    }

    pub(super) fn rename_command(&mut self, app: &mut ChatApp, driver: &Driver, argument: &str) {
        let Some(title) = parse_title(argument) else {
            let usage = tr_for(
                app.language,
                "dialogs.session_rename_usage",
                "Use /rename <title>, on one line.",
            );
            Self::notice(app, usage);
            return;
        };
        if let Some(reference) = self.session_target(app, self.caps.steer) {
            self.send(app, driver, Action::Rename(reference, title.to_owned()));
        }
    }

    pub(super) fn fork_command(&mut self, app: &mut ChatApp, driver: &Driver, argument: &str) {
        let before = match ForkCommand::parse(argument) {
            Some(ForkCommand::Whole) => None,
            Some(ForkCommand::List) => {
                self.list_own_messages(app);
                return;
            }
            Some(ForkCommand::Before(number)) if number <= self.own_messages.len() => {
                Some(self.own_messages[number - 1].0.clone())
            }
            _ => {
                let usage = tr_for(
                    app.language,
                    "dialogs.session_fork_usage",
                    "Use /fork, /fork list, or /fork <n> to copy only what comes before your message n.",
                );
                Self::notice(app, usage);
                return;
            }
        };
        if let Some(reference) = self.session_target(app, self.caps.steer) {
            self.send(app, driver, Action::Fork(reference, before));
        }
    }

    fn list_own_messages(&self, app: &mut ChatApp) {
        if self.own_messages.is_empty() {
            let text = tr_for(
                app.language,
                "dialogs.session_fork_empty",
                "None of your messages is displayed here.",
            );
            Self::notice(app, text);
        }
        for (index, (_, preview)) in self.own_messages.iter().enumerate() {
            Self::notice(app, &format!("{}. {preview}", index + 1));
        }
    }

    pub(super) fn export_command(&mut self, app: &mut ChatApp, driver: &Driver, argument: &str) {
        let Some(request) = parse_export(argument) else {
            let usage = tr_for(
                app.language,
                "dialogs.session_export_usage",
                "Use /export [--format md|json] [--datei <path>] [--max-chars <n>] [--tools|--no-tools] [--reasoning-summary].",
            );
            Self::notice(app, usage);
            return;
        };
        let Some(reference) = self.session_target(app, self.caps.observe) else {
            return;
        };
        if self.export.is_some() {
            self.session_note(app, &SessionNote::Busy);
            return;
        }
        self.export = Some((reference.session.clone(), request));
        if !self.send(app, driver, Action::ReadTranscript(reference)) {
            self.export = None;
        }
    }

    /// The host confirmed a new title of the selected chat.
    pub(super) fn renamed(&self, app: &mut ChatApp, title: String) {
        app.set_session_title(sanitize_inline(&title));
        self.session_note(app, &SessionNote::Renamed(title));
    }

    /// Ends the pending export of the selected chat.
    pub(super) fn finish_export(
        &mut self,
        app: &mut ChatApp,
        session: &SessionRef,
        transcript: Result<Vec<TurnItem>, SessionNote>,
    ) {
        let Some((_, request)) = self.export.take().filter(|(pending, _)| pending == session)
        else {
            return;
        };
        match transcript {
            Ok(items) => {
                let text = write_export(app, &session.id, &request, &items);
                Self::notice(app, &text);
            }
            Err(note) => self.session_note(app, &note),
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::items::{
        AssistantMessageItem, ErrorItem, ReasoningItem, ToolCallItem, ToolResultItem,
    };
    use harw_protocol::session_wire::SessionFileRef;
    use harw_types::ToolCallId;

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn text(text: &str) -> Vec<ContentPart> {
        vec![ContentPart::Text { text: text.into() }]
    }

    fn asked(words: &str) -> TurnItem {
        TurnItem::UserMessage(UserMessageItem {
            files: Vec::new(),
            file_context: String::new(),
            id: ItemId::new(),
            content: text(words),
        })
    }

    fn answered(words: &str) -> TurnItem {
        TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::new(),
            content: text(words),
            phase: None,
        })
    }

    /// An attached view and the chat it shows.
    fn view() -> (View, ChatApp, SessionRef) {
        let visit = Visit::new();
        let mut view = View::new("worker".into(), visit.clone());
        let mut app = ChatApp::hosted(SessionId::new(), view.title());
        let target = AttachmentRef::for_test(visit, SessionId::new());
        view.apply(
            &mut app,
            DriverEvent::Attached(attachment_for_test(&target, true)),
        );
        app.session_ui.export_entries.clear();
        (view, app, target.session)
    }

    fn system(app: &ChatApp) -> Vec<&str> {
        app.session_ui
            .export_entries
            .iter()
            .filter_map(|entry| match entry {
                ExportEntry::System(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_mistake_refuses_the_export_line() -> TestResult {
        let plain = parse_export("").ok_or(TestError::Missing("defaults"))?;
        assert_eq!(plain.format, ExportOutputFormat::Markdown);
        assert!(plain.include_tool_calls && !plain.include_reasoning_summary);
        assert_eq!((plain.path, plain.max_chars), (None, None));

        let full = parse_export(
            "--no-tools --reasoning-summary --format json --datei \"my chat.json\" --max-chars 90",
        )
        .ok_or(TestError::Missing("all flags"))?;
        assert_eq!(full.format, ExportOutputFormat::Json);
        assert!(!full.include_tool_calls && full.include_reasoning_summary);
        assert_eq!(full.path.as_deref(), Some("my chat.json"));
        assert_eq!(full.max_chars, Some(90));

        for wrong in [
            "--unknown",
            "chat.md",
            "--format",
            "--format pdf",
            "--datei",
            "--datei --tools",
            "--datei \"\"",
            "--max-chars 0",
            "--max-chars many",
            "--datei \"open",
        ] {
            assert!(parse_export(wrong).is_none(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn titles_and_fork_points_are_checked_before_sending() {
        assert_eq!(parse_title("  New title "), Some("New title"));
        for wrong in ["", "   ", "two\nlines", "bell\u{7}"] {
            assert_eq!(parse_title(wrong), None);
        }
        assert_eq!(ForkCommand::parse(""), Some(ForkCommand::Whole));
        assert_eq!(ForkCommand::parse("list"), Some(ForkCommand::List));
        assert_eq!(ForkCommand::parse("2"), Some(ForkCommand::Before(2)));
        for wrong in ["0", "-1", "two", "1 2"] {
            assert_eq!(ForkCommand::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn items_keep_files_and_orphaned_results_but_no_raw_reasoning() -> TestResult {
        let call_id = ToolCallId::new();
        let result = |call_id: &ToolCallId| {
            TurnItem::ToolResult(ToolResultItem {
                id: ItemId::new(),
                call_id: call_id.clone(),
                result: ToolCallResult::Error {
                    message: "failed".into(),
                },
                duration_ms: 3,
                trust: ResultTrust::Untrusted,
            })
        };
        let entries = export_entries(&[
            TurnItem::UserMessage(UserMessageItem {
                files: vec![SessionFileRef {
                    file_id: "file".into(),
                    name: "notes.txt".into(),
                    mime: "text/plain".into(),
                    size_bytes: 1,
                    sha256: String::new(),
                }],
                file_context: String::new(),
                id: ItemId::new(),
                content: text("look"),
            }),
            TurnItem::Reasoning(ReasoningItem {
                id: ItemId::new(),
                summary_text: vec!["one".into(), "two".into()],
                raw_content: vec!["private thought".into()],
            }),
            TurnItem::ToolCall(ToolCallItem {
                id: ItemId::new(),
                call_id: call_id.clone(),
                tool_name: "shell".into(),
                arguments: serde_json::json!({}),
            }),
            result(&call_id),
            result(&ToolCallId::new()),
            TurnItem::Error(ErrorItem {
                id: ItemId::new(),
                message: "broken".into(),
                retryable: true,
            }),
            answered("done"),
        ]);
        let [
            ExportEntry::User(user),
            ExportEntry::Reasoning(reasoning),
            ExportEntry::ToolCall { .. },
            ExportEntry::ToolResult {
                tool_name: Some(name),
                ..
            },
            ExportEntry::ToolResult {
                tool_name: None, ..
            },
            ExportEntry::Error(error),
            ExportEntry::Assistant(answer),
        ] = entries.as_slice()
        else {
            return Err(TestError::Unexpected(format!("{entries:?}")));
        };
        assert_eq!(user, "look\n[notes.txt]");
        assert_eq!(reasoning, "one\n\ntwo");
        assert_eq!(name, "shell");
        assert_eq!(error.code.as_deref(), Some("retryable"));
        assert_eq!(answer, "done");
        Ok(())
    }

    #[test]
    fn a_complete_transcript_is_written_beside_an_existing_file() -> TestResult {
        let folder = tempfile::tempdir().map_err(ctx("temporary folder"))?;
        let path = folder.path().join("chat.md");
        std::fs::write(&path, "mine").map_err(ctx("existing file"))?;
        let (mut view, mut app, session) = view();
        let mut request = parse_export("").ok_or(TestError::Missing("defaults"))?;
        request.path = Some(path.display().to_string());
        view.export = Some((session.clone(), request));
        view.apply(
            &mut app,
            DriverEvent::Transcript(session, Ok(vec![asked("first words"), answered("reply")])),
        );
        assert!(view.export.is_none());
        let kept = std::fs::read_to_string(&path).map_err(ctx("existing file"))?;
        assert_eq!(kept, "mine");
        let written = folder.path().join("chat-2.md");
        let content = std::fs::read_to_string(&written).map_err(ctx("written export"))?;
        assert!(content.contains("first words") && content.contains("reply"));
        assert!(system(&app).iter().any(|line| line.contains("chat-2.md")));
        Ok(())
    }

    #[test]
    fn a_gap_or_another_chat_writes_nothing() -> TestResult {
        let folder = tempfile::tempdir().map_err(ctx("temporary folder"))?;
        let (mut view, mut app, session) = view();
        let mut request = parse_export("").ok_or(TestError::Missing("defaults"))?;
        request.path = Some(folder.path().join("chat.md").display().to_string());
        view.export = Some((session.clone(), request));
        let other = AttachmentRef::for_test(view.visit.clone(), SessionId::new()).session;
        view.apply(
            &mut app,
            DriverEvent::Transcript(other, Ok(vec![asked("foreign")])),
        );
        assert!(view.export.is_some());
        view.apply(
            &mut app,
            DriverEvent::Transcript(session, Err(SessionNote::Gap)),
        );
        assert!(view.export.is_none());
        assert_eq!(system(&app), [SessionNote::Gap.text(app.language)]);
        let mut files = std::fs::read_dir(folder.path()).map_err(ctx("folder"))?;
        assert!(files.next().is_none());
        Ok(())
    }

    #[test]
    fn own_messages_are_numbered_once_and_a_new_title_is_shown() {
        let (mut view, mut app, session) = view();
        let long = asked(&"word ".repeat(40));
        for item in [asked("first"), long.clone(), long, answered("reply")] {
            view.item(&mut app, TurnId::new(), item);
        }
        app.session_ui.export_entries.clear();
        view.list_own_messages(&mut app);
        let lines = system(&app);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "1. first");
        assert!(lines[1].starts_with("2. word") && lines[1].ends_with('…'));

        view.apply(&mut app, DriverEvent::Renamed(session, "New title".into()));
        assert_eq!(app.session_title(), Some("New title"));
    }
}
