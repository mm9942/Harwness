//! Local operator commands for one explicitly selected read-only R18 target.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use harw_authority::Permission;
use harw_types::cancel::{CancelReason, CancelToken};
use harw_types::{IngressSurface, PermissionTier, PrincipalKind};
use ratatui::text::Line;
use tokio::sync::oneshot;

use super::ChatApp;
use crate::frame_requester::FrameRequester;
use crate::{Invocation, classify_input};

const NAME: &str = "remote-workspace";
const USAGE: &str = "/remote-workspace list <target.toml> | read <target.toml> <path> | list-dir <target.toml> <path> | use <target.toml> | stop | status | cancel";
const MAX_DISPLAY_CHARS: usize = 16_384;

/// A direct operation available to the local workspace operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteWorkspaceAction {
    /// Discover the exact grant's permitted operations.
    List,
    /// Read one workspace-relative file.
    Read(String),
    /// List one workspace-relative directory.
    ListDir(String),
    /// Offer the folder to the own agent as read tools.
    Use,
    /// End that offer.
    Stop,
    /// Show which folder the agent can read.
    Status,
}

/// One operator-selected private target file and one read-only operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteWorkspaceRequest {
    /// The explicitly selected owner-private target file. Empty for
    /// [`RemoteWorkspaceAction::Stop`] and [`RemoteWorkspaceAction::Status`],
    /// which concern the current choice.
    pub target: PathBuf,
    /// The selected operation and its optional remote path.
    pub action: RemoteWorkspaceAction,
}

/// The local composition root executes the request through the pinned client.
pub type RemoteWorkspaceRunner = Arc<
    dyn Fn(
            RemoteWorkspaceRequest,
            CancelToken,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(RemoteWorkspaceRequest),
    Cancel,
}

fn parse(raw: &str) -> Option<Result<Command, String>> {
    let raw = raw.trim_start();
    let args = match classify_input(raw) {
        Ok(Invocation::Command { name, raw_args }) if name == NAME => raw_args,
        Err(error)
            if raw.strip_prefix("/remote-workspace").is_some_and(|suffix| {
                suffix.is_empty()
                    || suffix.starts_with(':')
                    || suffix.starts_with(char::is_whitespace)
            }) =>
        {
            return Some(Err(error.to_string()));
        }
        _ => return None,
    };
    let no_target = String::new();
    let (target, action) = match args.as_slice() {
        [verb] => match verb.as_str() {
            "cancel" => return Some(Ok(Command::Cancel)),
            "stop" => (&no_target, RemoteWorkspaceAction::Stop),
            "status" => (&no_target, RemoteWorkspaceAction::Status),
            _ => return Some(Err(USAGE.to_owned())),
        },
        [verb, target] if !target.is_empty() => match verb.as_str() {
            "list" => (target, RemoteWorkspaceAction::List),
            "use" => (target, RemoteWorkspaceAction::Use),
            _ => return Some(Err(USAGE.to_owned())),
        },
        [verb, target, path] if !target.is_empty() && !path.is_empty() => match verb.as_str() {
            "read" => (target, RemoteWorkspaceAction::Read(path.clone())),
            "list-dir" => (target, RemoteWorkspaceAction::ListDir(path.clone())),
            _ => return Some(Err(USAGE.to_owned())),
        },
        _ => return Some(Err(USAGE.to_owned())),
    };
    Some(Ok(Command::Run(RemoteWorkspaceRequest {
        target: PathBuf::from(target),
        action,
    })))
}

struct Pending {
    /// A finished [`RemoteWorkspaceAction::Use`] has chosen the folder, which
    /// a later cancel does not take back.
    selects: bool,
    cancel: CancelToken,
    response: oneshot::Receiver<Result<String, String>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel(CancelReason::User);
    }
}

#[derive(Default)]
pub(super) struct State {
    runner: Option<RemoteWorkspaceRunner>,
    pending: Option<Pending>,
    waker: Option<FrameRequester>,
}

impl State {
    pub(super) fn set_waker(&mut self, waker: FrameRequester) {
        self.waker = Some(waker);
    }
}

impl ChatApp {
    pub(crate) fn install_remote_workspace(&mut self, runner: Option<RemoteWorkspaceRunner>) {
        let Some(runner) = runner else { return };
        self.remote_workspace.runner = Some(runner);
        if let Ok(spec) = crate::CommandSpec::new(
            NAME,
            Vec::<String>::new(),
            crate::CommandScope::TuiOnly,
            PermissionTier::Operator,
            crate::OutputSurface::Inline,
            crate::CommandDomain::Execution,
        ) {
            self.interaction.command_registry =
                std::mem::take(&mut self.interaction.command_registry).with_local_specs(vec![
                    spec.with_help("Read an explicitly selected remote workspace, or let the agent read it", USAGE, &[])
                        .local(),
                ]);
        }
    }
}

pub(super) fn intercept(app: &mut ChatApp, raw: &str) -> bool {
    let Some(command) = parse(raw) else {
        return false;
    };
    let admitted = app.runtime().is_some_and(|runtime| {
        let principal = runtime.principal();
        principal.kind() == PrincipalKind::Human
            && principal.surface() == IngressSurface::Tui
            && principal.tier() >= PermissionTier::Operator
            && app
                .sandbox
                .as_ref()
                .is_some_and(|sandbox| sandbox.permissions().contains(Permission::ReadWorkspace))
    }) && !app
        .interaction
        .hidden_commands
        .iter()
        .any(|name| name.eq_ignore_ascii_case(NAME));
    let Some((runner, waker)) = app
        .remote_workspace
        .runner
        .clone()
        .zip(app.remote_workspace.waker.clone())
        .filter(|_| admitted)
    else {
        show(
            app,
            "Remote workspace commands are unavailable in this session.",
        );
        return true;
    };
    if matches!(&command, Ok(Command::Run(request)) if request.action == RemoteWorkspaceAction::Stop)
    {
        // Dropping the request cancels it: stopping must not wait for it.
        app.remote_workspace.pending = None;
    }
    match command {
        Err(error) => show(app, &error),
        Ok(Command::Cancel) => {
            if let Some(pending) = &app.remote_workspace.pending {
                pending.cancel.cancel(CancelReason::User);
                show(app, "Cancelling remote workspace request…");
            } else {
                show(app, "No remote workspace request is running.");
            }
        }
        Ok(Command::Run(_)) if app.remote_workspace.pending.is_some() => {
            show(app, "A remote workspace request is already running.");
        }
        Ok(Command::Run(request)) => {
            let cancel = CancelToken::new();
            let started = match request.action {
                RemoteWorkspaceAction::List
                | RemoteWorkspaceAction::Read(_)
                | RemoteWorkspaceAction::ListDir(_) => {
                    Some("Reading the selected remote workspace…")
                }
                RemoteWorkspaceAction::Use => Some(crate::i18n::tr_for(
                    app.interface_language(),
                    "remote_folder.connecting",
                    "Connecting the remote folder. Until it is selected, the agent cannot read it.",
                )),
                RemoteWorkspaceAction::Stop | RemoteWorkspaceAction::Status => None,
            };
            let selects = request.action == RemoteWorkspaceAction::Use;
            let operation = runner(request, cancel.clone());
            let (send, response) = oneshot::channel();
            tokio::spawn(async move {
                let _ = send.send(operation.await);
                waker.schedule_frame();
            });
            app.remote_workspace.pending = Some(Pending {
                selects,
                cancel,
                response,
            });
            if let Some(started) = started {
                show(app, started);
            }
        }
    }
    true
}

pub(super) fn poll(app: &mut ChatApp) -> bool {
    use oneshot::error::TryRecvError;

    let Some(pending) = &mut app.remote_workspace.pending else {
        return false;
    };
    let result = match pending.response.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return false,
        Err(TryRecvError::Closed) => Err("Remote workspace task stopped.".to_owned()),
    };
    let cancelled = pending.cancel.is_cancelled() && !(pending.selects && result.is_ok());
    app.remote_workspace.pending = None;
    if cancelled {
        show(app, "Remote workspace request cancelled.");
    } else {
        match result {
            Ok(output) => show(app, &output),
            Err(error) => show(app, &format!("Remote workspace request failed. {error}")),
        }
    }
    true
}

fn show(app: &mut ChatApp, text: &str) {
    let mut chars = text.chars();
    let limited: String = chars.by_ref().take(MAX_DISPLAY_CHARS).collect();
    let sanitized = crate::sanitize::sanitize_display(&limited);
    let mut lines: Vec<Line<'static>> = sanitized
        .lines()
        .map(|line| Line::from(line.to_owned()))
        .collect();
    if chars.next().is_some() {
        lines.push(Line::from("Remote output truncated."));
    }
    // Display without adding a transcript item, export entry or model turn.
    app.push_lines(lines);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use harw_types::cancel::CancelToken;

    use super::{Command, Pending, RemoteWorkspaceAction, RemoteWorkspaceRequest, parse, show};
    use crate::app::tests::test_chat_app;
    use crate::test_support::TestResult;

    #[test]
    fn operator_read_requires_one_explicit_target_and_one_path() {
        assert_eq!(
            parse("/remote-workspace read '/private/My Target.toml' 'docs/My Notes.md'"),
            Some(Ok(Command::Run(RemoteWorkspaceRequest {
                target: PathBuf::from("/private/My Target.toml"),
                action: RemoteWorkspaceAction::Read("docs/My Notes.md".into()),
            }))),
        );
        assert!(matches!(
            parse("/remote-workspace read docs/notes.md"),
            Some(Err(_))
        ));
        assert!(matches!(
            parse("/remote-workspace read target.toml a b"),
            Some(Err(_))
        ));
        assert!(matches!(parse("/remote-workspace list ''"), Some(Err(_))));
    }

    #[test]
    fn only_the_operator_command_names_the_remote_workspace() {
        assert_eq!(parse("remote-workspace list target.toml"), None);
        assert_eq!(parse(r"\/remote-workspace list target.toml"), None);
        assert_eq!(parse("/remote-workspaces list target.toml"), None);
        assert_eq!(parse("/remote-workspace cancel"), Some(Ok(Command::Cancel)));
        assert!(matches!(
            parse("/remote-workspace write target.toml a"),
            Some(Err(_))
        ));
    }

    #[test]
    fn choosing_a_folder_names_one_target_and_ending_it_names_none() {
        let run = |target: &str, action| {
            Some(Ok(Command::Run(RemoteWorkspaceRequest {
                target: PathBuf::from(target),
                action,
            })))
        };
        assert_eq!(
            parse("/remote-workspace use '/private/My Target.toml'"),
            run("/private/My Target.toml", RemoteWorkspaceAction::Use),
        );
        assert_eq!(
            parse("/remote-workspace stop"),
            run("", RemoteWorkspaceAction::Stop)
        );
        assert_eq!(
            parse("/remote-workspace status"),
            run("", RemoteWorkspaceAction::Status)
        );
        for line in [
            "/remote-workspace use",
            "/remote-workspace use ''",
            "/remote-workspace use a.toml b",
            "/remote-workspace stop a.toml",
            "/remote-workspace status a.toml",
        ] {
            assert!(matches!(parse(line), Some(Err(_))), "{line}");
        }
    }

    #[tokio::test]
    async fn stop_ends_a_folder_that_is_still_connecting() -> TestResult {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use crate::frame_requester::frame_channel;
        use crate::runtime_root::tests::runtime_backed_app;
        use crate::test_support::ctx;

        let mut fixture = runtime_backed_app()?;
        let app = &mut fixture.app;
        let (waker, mut frames) = frame_channel();
        app.remote_workspace.set_waker(waker);
        let started: Arc<Mutex<Vec<(RemoteWorkspaceAction, CancelToken)>>> = Arc::default();
        let seen = Arc::clone(&started);
        app.install_remote_workspace(Some(Arc::new(move |request, cancel| {
            let waits = request.action == RemoteWorkspaceAction::Use;
            if let Ok(mut seen) = seen.lock() {
                seen.push((request.action, cancel));
            }
            Box::pin(async move {
                if waits {
                    std::future::pending::<()>().await;
                }
                Ok("done".to_owned())
            })
        })));
        let exported = app.session_ui.export_entries.len();
        assert!(super::intercept(app, "/remote-workspace use target.toml"));
        // Everything but stopping waits for the running request.
        assert!(super::intercept(app, "/remote-workspace status"));
        assert!(super::intercept(app, "/remote-workspace stop"));
        {
            let started = started.lock().map_err(ctx("runner calls"))?;
            let actions: Vec<_> = started.iter().map(|(action, _)| action.clone()).collect();
            assert_eq!(
                actions,
                [RemoteWorkspaceAction::Use, RemoteWorkspaceAction::Stop]
            );
            assert!(started[0].1.is_cancelled());
            assert!(!started[1].1.is_cancelled());
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), frames.recv())
                .await
                .map_err(ctx("workspace response frame"))?,
            Some(()),
        );
        assert!(super::poll(app));
        assert!(app.remote_workspace.pending.is_none());
        assert_eq!(app.session_ui.export_entries.len(), exported);
        Ok(())
    }

    #[test]
    fn a_cancel_after_the_choice_still_shows_what_the_agent_can_read() -> TestResult {
        use harw_types::cancel::CancelReason;

        use crate::test_support::TestError;

        let mut app = test_chat_app()?;
        for (selects, result, shown) in [
            (true, Ok("folder is selected"), "folder is selected"),
            (true, Err("stopped"), "request cancelled"),
            (false, Ok("remote contents"), "request cancelled"),
        ] {
            let cancel = CancelToken::new();
            cancel.cancel(CancelReason::User);
            let (send, response) = tokio::sync::oneshot::channel();
            assert!(
                send.send(result.map(str::to_owned).map_err(str::to_owned))
                    .is_ok()
            );
            app.remote_workspace.pending = Some(Pending {
                selects,
                cancel,
                response,
            });
            assert!(super::poll(&mut app));
            assert!(app.remote_workspace.pending.is_none());
            let cell = app
                .conversation
                .cells
                .last()
                .ok_or(TestError::Missing("workspace answer"))?;
            let text: String = cell
                .display_lines(120, crate::style::Theme::Dark)
                .into_iter()
                .flat_map(|line| line.spans)
                .map(|span| span.content.into_owned())
                .collect();
            assert!(text.contains(shown), "{shown}");
        }
        Ok(())
    }

    #[test]
    fn replacing_the_view_cancels_its_local_workspace_request() {
        let cancel = CancelToken::new();
        let (_send, response) = tokio::sync::oneshot::channel();
        drop(Pending {
            selects: false,
            cancel: cancel.clone(),
            response,
        });
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn operator_read_shows_the_selected_remote_source_outside_chat() -> TestResult {
        use std::sync::Arc;
        use std::time::Duration;

        use crate::app::{
            BusyKeyOutcome, LineAction, classify_line, render_viewport, route_busy_command,
        };
        use crate::frame_requester::frame_channel;
        use crate::runtime_root::tests::runtime_backed_app;
        use crate::spinner::Spinner;
        use crate::test_support::{TestError, ctx, display_buffer_text};

        let mut fixture = runtime_backed_app()?;
        let app = &mut fixture.app;
        let (waker, mut frames) = frame_channel();
        app.remote_workspace.set_waker(waker);
        // Only the runner is simulated. The operator, sandbox, command dispatch,
        // frame delivery and viewport all use the ordinary TUI path.
        app.install_remote_workspace(Some(Arc::new(|request, cancel| {
            assert_eq!(request.target, PathBuf::from("My Target.toml"));
            assert_eq!(
                request.action,
                RemoteWorkspaceAction::Read("docs/My Notes.md".into())
            );
            assert!(!cancel.is_cancelled());
            Box::pin(async {
                Ok(concat!(
                    "Remote workspace fixture-listener / exact-session [untrusted]\n",
                    "remote-only contents",
                )
                .to_owned())
            })
        })));
        let exported = app.session_ui.export_entries.len();
        let LineAction::Command(raw) =
            classify_line("/remote-workspace read 'My Target.toml' 'docs/My Notes.md'")
        else {
            return Err(TestError::Missing("direct workspace command"));
        };
        assert_eq!(route_busy_command(app, raw), BusyKeyOutcome::Redraw);
        assert!(app.remote_workspace.pending.is_some());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), frames.recv())
                .await
                .map_err(ctx("workspace response frame"))?,
            Some(()),
        );
        assert!(super::poll(app));
        assert!(app.remote_workspace.pending.is_none());

        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 32))
            .map_err(ctx("workspace test terminal"))?;
        terminal
            .draw(|frame| render_viewport(frame, app, &Spinner::new(), None))
            .map_err(ctx("draw workspace result"))?;
        let screen = display_buffer_text(terminal.backend().buffer());
        assert!(screen.contains("Remote workspace fixture-listener / exact-session [untrusted]"));
        assert!(screen.contains("remote-only contents"));
        assert!(app.turn_ui.pending_turns.is_empty());
        assert!(app.turn_ui.deferred_input.is_empty());
        assert_eq!(app.session_ui.export_entries.len(), exported);
        let history = fixture
            .assembly
            .state_store()
            .load_history(fixture.assembly.root_session_id())
            .await
            .map_err(ctx("workspace model history"))?;
        assert!(history.is_empty());
        Ok(())
    }

    #[test]
    fn remote_result_is_shown_without_entering_the_export() -> TestResult {
        let mut app = test_chat_app()?;
        let cells = app.cells_len();
        let exported = app.session_ui.export_entries.len();
        show(
            &mut app,
            "Remote workspace fixture [untrusted]\nexample contents",
        );
        assert_eq!(app.cells_len(), cells + 1);
        assert_eq!(app.session_ui.export_entries.len(), exported);
        Ok(())
    }
}
