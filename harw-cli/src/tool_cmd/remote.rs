//! Explicit private workspace target for the dedicated R18 tool provider.

use std::fs::File;
use std::io::Read as _;
use std::os::{fd::AsFd as _, unix::fs::MetadataExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_config::UiLanguage;
use harw_extension_api::ToolProvider;
use harw_local_host::remote_folder::{
    FolderStatus, FolderTarget, RemoteFolder, RemoteFolderOpener, RemoteFolderTools,
};
use harw_onion::{OnionClient, OnionClientConfig};
use harw_session_remote::{
    AgentToolConnection, AgentToolTarget, ConnectCancellation, OnionConnectBudgets,
    connect_agent_tools,
};
use harw_tool_remote::{RemoteToolProvider, RemoteWorkspaceProvider};
use harw_tools::{
    ExecutionPlacement, ToolCall, ToolExecutionContext, ToolExecutorFuture, ToolName, ToolOutput,
    ToolsError,
};
use harw_tui::i18n::tr_args_for;
use harw_tui::{RemoteWorkspaceAction, RemoteWorkspaceRequest, RemoteWorkspaceRunner};
use harw_types::cancel::{CancelReason, CancelToken};
use harw_types::{NodeId, SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
use serde::Deserialize;
use serde_json::json;

use crate::cli::{GlobalArgs, RemoteToolAction};
use crate::output::Printer;

const PROFILE_MAX_BYTES: u64 = 12 * 1024;
const CLIENT_STATE: &str = "r18-agent-tools-client";

/// Owner-supplied TOML for one workspace grant. The gateway's actual tenant
/// and workspace binding are determined by its exact hosted session.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceTarget {
    onion: String,
    gateway_node: NodeId,
    gateway_public_key_hex: String,
    agent_node: NodeId,
    agent_fingerprint_hex: String,
    session: SessionId,
}

pub(super) fn run(g: &GlobalArgs, action: &RemoteToolAction) -> Result<(), String> {
    let (workspace, action) = match action {
        RemoteToolAction::List { workspace } => (workspace, RemoteWorkspaceAction::List),
        RemoteToolAction::Read { workspace, path } => {
            (workspace, RemoteWorkspaceAction::Read(path.clone()))
        }
        RemoteToolAction::ListDir { workspace, path } => {
            (workspace, RemoteWorkspaceAction::ListDir(path.clone()))
        }
    };
    let request = RemoteWorkspaceRequest {
        target: workspace.target.clone(),
        action,
    };
    let home = crate::home::resolve_home(g.home.clone())?;
    let name = g
        .profile
        .clone()
        .unwrap_or_else(|| harw_home::active_profile_name(&home));
    let printer = Printer::new(g.output());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let connection_cancel = ConnectCancellation::new();
        let tool_cancel = CancelToken::new();
        let command = request_workspace(
            &home,
            &name,
            &request,
            tool_cancel.clone(),
            &connection_cancel,
        );
        tokio::pin!(command);
        tokio::select! {
            biased;
            result = &mut command => {
                let result = result?;
                printer.value(&result.text, result.data)
            },
            signal = tokio::signal::ctrl_c() => {
                connection_cancel.cancel();
                tool_cancel.cancel(CancelReason::User);
                let _ = command.await;
                signal.map_err(|error| error.to_string())?;
                Err(cancelled())
            }
        }
    })
}

/// Direct human requests use the same read-only path as `harw tool remote`.
/// `folder` holds the read tools of the chat's own agent; without it no folder
/// can be offered to the agent.
pub(crate) fn tui_runner(
    home: PathBuf,
    folder: Option<RemoteFolderTools>,
) -> RemoteWorkspaceRunner {
    let name = harw_home::active_profile_name(&home);
    Arc::new(move |request, tool_cancel| {
        let home = home.clone();
        let name = name.clone();
        let folder = folder.clone();
        Box::pin(async move {
            match request.action {
                RemoteWorkspaceAction::Use => {
                    return use_folder(home, name, folder, request.target, tool_cancel).await;
                }
                RemoteWorkspaceAction::Stop | RemoteWorkspaceAction::Status => {
                    let language = language_of(&home);
                    let folder = folder.ok_or_else(|| not_allowed(language))?;
                    if request.action == RemoteWorkspaceAction::Stop && folder.choice().clear() {
                        return Ok(tr_args_for(
                            language,
                            "remote_folder.stopped",
                            "The agent can no longer read the remote folder.",
                            &[],
                        ));
                    }
                    return Ok(folder_status(language, &folder));
                }
                RemoteWorkspaceAction::List
                | RemoteWorkspaceAction::Read(_)
                | RemoteWorkspaceAction::ListDir(_) => {}
            }
            tokio::task::spawn_blocking(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(async {
                    let connection_cancel = ConnectCancellation::new();
                    let operation = request_workspace(
                        &home,
                        &name,
                        &request,
                        tool_cancel.clone(),
                        &connection_cancel,
                    );
                    tokio::pin!(operation);
                    tokio::select! {
                        biased;
                        () = tool_cancel.cancelled() => {
                            connection_cancel.cancel();
                            let _ = operation.await;
                            Err(cancelled())
                        },
                        result = &mut operation => result.map(|result| format!(
                            "Remote workspace {} / {} [untrusted]\n{}",
                            result.node, result.session, result.text,
                        )),
                    }
                })
            })
            .await
            .map_err(|_| "Remote workspace task stopped".to_owned())?
        })
    })
}

fn language_of(home: &Path) -> UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English)
}

fn not_allowed(language: UiLanguage) -> String {
    tr_args_for(
        language,
        "remote_folder.not_allowed",
        "The rules of this session do not allow its agent to read a remote folder.",
        &[],
    )
}

/// The choice as the operator sees it, with the tools the rules admit.
fn folder_status(language: UiLanguage, folder: &RemoteFolderTools) -> String {
    let text = |key, english, args: &[(&str, &str)]| tr_args_for(language, key, english, args);
    match folder.choice().status() {
        FolderStatus::None => text(
            "remote_folder.none",
            "The agent cannot read any remote folder.",
            &[],
        ),
        FolderStatus::Connecting => text(
            "remote_folder.connecting",
            "Connecting the remote folder. Until it is selected, the agent cannot read it.",
            &[],
        ),
        FolderStatus::Selected {
            target,
            reads,
            lists,
        } => text(
            "remote_folder.selected",
            "The agent can read the remote folder {folder} from your next message on.\nGateway fingerprint: {fingerprint}\nTools: {tools}\nWhat it reads goes to the model of this chat. Plan and Explore mode hide these tools. The selection ends with the connection or with /remote-workspace stop.",
            &[
                ("folder", &target.label()),
                ("fingerprint", &target.fingerprint_hex),
                ("tools", &folder.admitted_tools(reads, lists).join(", ")),
            ],
        ),
        FolderStatus::Ended { target } => text(
            "remote_folder.ended",
            "The connection to the remote folder {folder} has ended. Select it again to use it.",
            &[("folder", &target.label())],
        ),
        FolderStatus::Failed(reason) => text(
            "remote_folder.failed",
            "The remote folder could not be selected: {reason}",
            &[("reason", &reason)],
        ),
    }
}

/// Connects the folder of `path` and offers it to the agent behind `folder`.
/// Nothing is connected when the rules of the session admit no such tool.
async fn use_folder(
    home: PathBuf,
    profile: String,
    folder: Option<RemoteFolderTools>,
    path: PathBuf,
    cancel: CancelToken,
) -> Result<String, String> {
    let language = language_of(&home);
    let folder = folder
        .filter(|folder| !folder.admitted_tools(true, true).is_empty())
        .ok_or_else(|| not_allowed(language))?;
    let ticket = folder.choice().begin(cancel.clone());
    let opened = open_folder(home, profile, path, cancel.clone()).await;
    if cancel.is_cancelled() {
        // The ticket leaves nothing behind.
        if let Ok(late) = opened {
            late.retire();
        }
        return Err(cancelled());
    }
    if let Ok(granted) = &opened
        && (granted.reads() || granted.lists())
        && folder
            .admitted_tools(granted.reads(), granted.lists())
            .is_empty()
    {
        granted.retire();
        return Err(not_allowed(language));
    }
    let selected = ticket.finish(opened);
    let status = folder_status(language, &folder);
    if selected { Ok(status) } else { Err(status) }
}

/// Selects the folder a chat was started with.
pub(crate) fn use_folder_at_start(
    home: PathBuf,
    folder: RemoteFolderTools,
    path: PathBuf,
) -> Result<(), String> {
    let profile = harw_home::active_profile_name(&home);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(use_folder(
            home,
            profile,
            Some(folder),
            path,
            CancelToken::new(),
        ))
        .map(|_| ())
}

/// One authenticated workspace connection for as long as the operator offers
/// it to the agent. It never connects again.
struct ConnectedFolder {
    /// Runs the connection. The calls come from the runtime of the chat.
    runtime: Option<tokio::runtime::Runtime>,
    connection: Arc<AgentToolConnection>,
    provider: RemoteToolProvider,
    target: FolderTarget,
    reads: bool,
    lists: bool,
}

impl RemoteFolder for ConnectedFolder {
    fn target(&self) -> &FolderTarget {
        &self.target
    }

    fn reads(&self) -> bool {
        self.reads
    }

    fn lists(&self) -> bool {
        self.lists
    }

    fn is_current(&self) -> bool {
        self.connection.is_live()
    }

    fn call<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        directory: bool,
        path: &'a str,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let name = ToolName::new(if directory { "fs.list" } else { "fs.read" });
            let executor = self
                .provider
                .executor(&name)
                .ok_or_else(|| ToolsError::NotFound {
                    name: name.as_str().to_owned(),
                })?;
            let call = ToolCall {
                id: ToolCallId::new(),
                name,
                arguments: json!({"path": path}),
            };
            let placed = executor.execute_placed(context, &call).await;
            let output = placed.output?;
            let from_target = matches!(
                &placed.placement,
                Some(ExecutionPlacement::Gateway { node })
                    if node.as_ref().is_none_or(|node| *node == self.target.gateway)
            );
            if matches!(output, ToolOutput::Error { .. }) || from_target {
                Ok(output)
            } else {
                Err(ToolsError::ExecutionFailed(
                    "the answer does not name the selected gateway".to_owned(),
                ))
            }
        })
    }

    fn retire(&self) {
        self.connection.retire();
    }
}

impl Drop for ConnectedFolder {
    fn drop(&mut self) {
        self.connection.retire();
        if let Some(runtime) = self.runtime.take() {
            // The last owner may be an async task, which must not block.
            runtime.shutdown_background();
        }
    }
}

/// Opens the folder of the private target file `path`, over the same pinned
/// connection the direct commands use. `cancel` ends the attempt.
pub(crate) async fn open_folder(
    home: PathBuf,
    profile: String,
    path: PathBuf,
    cancel: CancelToken,
) -> Result<Arc<dyn RemoteFolder>, String> {
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let connected = runtime.block_on(async {
            let connection_cancel = ConnectCancellation::new();
            let connecting = async {
                let (target, agent_node, fingerprint, client_state) =
                    load_target(&home, &profile, &path)?;
                let (connection, provider) = connect_target(
                    &home,
                    &profile,
                    &client_state,
                    &target,
                    agent_node,
                    fingerprint,
                    &connection_cancel,
                )
                .await?;
                Ok::<_, String>((target, connection, provider))
            };
            tokio::pin!(connecting);
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    connection_cancel.cancel();
                    let _ = connecting.await;
                    Err(cancelled())
                },
                connected = &mut connecting => connected,
            }
        });
        let (target, connection, provider) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                runtime.shutdown_background();
                return Err(error);
            }
        };
        let (reads, lists) = {
            let granted = provider.tool_names();
            (granted.contains(&"fs.read"), granted.contains(&"fs.list"))
        };
        Ok(Arc::new(ConnectedFolder {
            runtime: Some(runtime),
            connection,
            provider,
            target: FolderTarget {
                gateway: target.node().as_str().to_owned(),
                fingerprint_hex: target
                    .fingerprint()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                session: target.session().as_str().to_owned(),
            },
            reads,
            lists,
        }) as Arc<dyn RemoteFolder>)
    })
    .await
    .map_err(|_| "Remote workspace task stopped".to_owned())?
}

/// [`open_folder`] for the sessions of a local host.
pub(crate) fn folder_opener(home: PathBuf, profile: String) -> RemoteFolderOpener {
    Arc::new(move |path, cancel| Box::pin(open_folder(home.clone(), profile.clone(), path, cancel)))
}

struct WorkspaceResult {
    node: NodeId,
    session: SessionId,
    text: String,
    data: serde_json::Value,
}

async fn request_workspace(
    home: &Path,
    name: &str,
    request: &RemoteWorkspaceRequest,
    tool_cancel: CancelToken,
    connection_cancel: &ConnectCancellation,
) -> Result<WorkspaceResult, String> {
    let operation = match &request.action {
        RemoteWorkspaceAction::List => None,
        RemoteWorkspaceAction::Read(path) => Some(("fs.read", workspace_path(path)?)),
        RemoteWorkspaceAction::ListDir(path) => Some(("fs.list", workspace_path(path)?)),
        RemoteWorkspaceAction::Use | RemoteWorkspaceAction::Stop | RemoteWorkspaceAction::Status => {
            return Err("Diese Aktion gibt es nur im interaktiven Chat".into());
        }
    };
    let (target, agent_node, fingerprint, client_state) = load_target(home, name, &request.target)?;
    let (_connection, provider) = connect_target(
        home,
        name,
        &client_state,
        &target,
        agent_node,
        fingerprint,
        connection_cancel,
    )
    .await?;
    let (text, data) = match operation {
        Some((tool, path)) => {
            execute(&provider, &target, &client_state, tool, path, tool_cancel).await?
        }
        None => (
            provider.tool_names().join("\n"),
            json!({
                "gateway": target.node().as_str(),
                "session": target.session().as_str(),
                "tools": provider.tools(),
            }),
        ),
    };
    Ok(WorkspaceResult {
        node: target.node().clone(),
        session: target.session().clone(),
        text,
        data,
    })
}

/// Select the same owner-private target and connection used by the direct CLI.
pub(crate) async fn connect_catalog(
    home: &Path,
    path: &Path,
    cancellation: &ConnectCancellation,
) -> Result<RemoteWorkspaceProvider, String> {
    let profile = harw_home::active_profile_name(home);
    let (target, agent_node, fingerprint, client_state) = load_target(home, &profile, path)?;
    let (connection, provider) = connect_target(
        home,
        &profile,
        &client_state,
        &target,
        agent_node,
        fingerprint,
        cancellation,
    )
    .await?;
    RemoteWorkspaceProvider::new(&provider, target.node(), target.fingerprint(), move || {
        connection.is_live()
    })
    .map_err(|error| error.to_string())
}

fn load_target(
    home: &Path,
    name: &str,
    path: &Path,
) -> Result<(AgentToolTarget, NodeId, [u8; 32], PathBuf), String> {
    let text = read_private_target(path)?;
    let profile: WorkspaceTarget =
        toml::from_str(&text).map_err(|_| "Ungültiges Remote-Workspace-Profil".to_owned())?;
    let target = AgentToolTarget::new(
        profile
            .onion
            .parse()
            .map_err(|_| "Ungültige Onion-Adresse im Workspace-Profil")?,
        profile.gateway_node,
        crate::session_listener::decode_hex(&profile.gateway_public_key_hex)
            .ok_or("Ungültiger Gateway-Schlüssel im Workspace-Profil")?,
        profile.session,
    )
    .map_err(|error| error.to_string())?;
    let agent_fingerprint: [u8; 32] =
        crate::session_listener::decode_hex(&profile.agent_fingerprint_hex)
            .and_then(|bytes| bytes.try_into().ok())
            .filter(|value| *value != [0; 32])
            .ok_or("Ungültiger Agentenschlüssel-Fingerabdruck im Workspace-Profil")?;
    if &profile.agent_node == target.node() || agent_fingerprint == target.fingerprint() {
        return Err("Workspace-Agent und Gateway benötigen getrennte Node-Pins".into());
    }

    let client_state = harw_home::profile_dir(home, name)
        .map_err(|error| error.to_string())?
        .join(CLIENT_STATE);
    let state = client_state.join("state");
    let cache = client_state.join("cache");
    for path in [&client_state, &state, &cache] {
        crate::session_serve::private_dir(path)?;
        private_directory(path)?;
    }

    Ok((target, profile.agent_node, agent_fingerprint, client_state))
}

async fn connect_target(
    home: &Path,
    name: &str,
    client_state: &Path,
    target: &AgentToolTarget,
    agent_node: NodeId,
    fingerprint: [u8; 32],
    connection_cancel: &ConnectCancellation,
) -> Result<(Arc<AgentToolConnection>, RemoteToolProvider), String> {
    let local = tokio::select! {
        biased;
        () = connection_cancel.cancelled() => return Err(cancelled()),
        identity = crate::attach_cmd::load_agent_identity_for_profile(
            home, name, agent_node, fingerprint,
        ) => identity?,
    };
    let client = Arc::new(
        OnionClient::launch(&OnionClientConfig::new(
            client_state.join("state"),
            client_state.join("cache"),
        ))
        .map_err(|error| error.to_string())?,
    );
    let connection = Arc::new(
        connect_agent_tools(
            target,
            &local,
            &client,
            OnionConnectBudgets::default(),
            connection_cancel,
        )
        .await
        .map_err(|error| error.to_string())?,
    );
    let provider = tokio::select! {
        biased;
        () = connection_cancel.cancelled() => {
            connection.retire();
            return Err(cancelled());
        },
        provider = RemoteToolProvider::connect(connection.clone(), target.session().clone()) =>
            provider.map_err(|error| terminal_text(&error.to_string()))?,
    };
    Ok((connection, provider))
}

async fn execute(
    provider: &RemoteToolProvider,
    target: &AgentToolTarget,
    client_state: &Path,
    tool: &str,
    path: &str,
    cancel: CancelToken,
) -> Result<(String, serde_json::Value), String> {
    let name = ToolName::new(tool);
    let executor = provider
        .executor(&name)
        .ok_or_else(|| format!("{tool} ist für diese Remote-Sitzung nicht freigegeben"))?;
    // ToolExecutionContext needs a workspace binding even for the proxy.
    // Its empty local permissions confer neither local file nor process access.
    let tenant = TenantId::new();
    let workspace = WorkspaceId::new();
    let registry = WorkspaceRegistry::build(
        client_state,
        [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: PathBuf::from("."),
        }],
    )
    .map_err(|error| error.to_string())?;
    let binding = registry
        .resolve(&tenant, &workspace)
        .map_err(|error| error.to_string())?;
    let context = ToolExecutionContext::new(
        target.session().clone(),
        TurnId::new(),
        SandboxSpec::from_resolved(binding, PermissionSet::empty()),
    )
    .with_cancel(cancel);
    let call = ToolCall {
        id: ToolCallId::new(),
        name,
        arguments: json!({"path": path}),
    };
    let result = executor.execute_placed(&context, &call).await;
    let output = result
        .output
        .map_err(|error| terminal_text(&error.to_string()))?;
    let text = match &output {
        ToolOutput::Text { content } => terminal_text(content),
        ToolOutput::Json { content } => {
            serde_json::to_string_pretty(content).map_err(|error| error.to_string())?
        }
        ToolOutput::Error { message } => return Err(terminal_text(message)),
    };
    if !matches!(result.placement, Some(ExecutionPlacement::Gateway { .. })) {
        return Err("Gateway-Platzierung der Tool-Antwort fehlt".into());
    }
    Ok((
        text,
        json!({
            "gateway": target.node().as_str(),
            "session": target.session().as_str(),
            "tool": tool,
            "trust": "untrusted",
            "result": output,
        }),
    ))
}

fn workspace_path(path: &str) -> Result<&str, String> {
    if path.is_empty()
        || path.contains('\0')
        || !Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err("Pfad muss relativ zum gewählten Workspace sein".into());
    }
    Ok(path)
}

fn cancelled() -> String {
    "Remote-Workspace-Aufruf abgebrochen".into()
}

fn terminal_text(text: &str) -> String {
    let mut output = String::new();
    for character in text.chars() {
        if character.is_control() && !matches!(character, '\n' | '\t') {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

fn private_directory(path: &Path) -> Result<File, String> {
    let unavailable = || "Privates Verzeichnis für Remote-Workspace nicht verfügbar".to_owned();
    let dir = File::from(harw_fsutil::open_dir_nofollow(path).map_err(|_| unavailable())?);
    harw_fsutil::ensure_owned_directory(&dir).map_err(|_| unavailable())?;
    if dir.metadata().map_err(|_| unavailable())?.mode() & 0o077 != 0 {
        return Err(unavailable());
    }
    Ok(dir)
}

fn read_private_target(path: &Path) -> Result<String, String> {
    let unavailable =
        || "Remote-Workspace-Profil muss eine private, reguläre TOML-Datei sein".to_owned();
    let directory = path
        .parent()
        .filter(|part| !part.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = Path::new(path.file_name().ok_or_else(unavailable)?);
    let dir = private_directory(directory)?;
    let file = harw_fsutil::open_beneath(dir.as_fd(), filename, harw_fsutil::OpenMode::read_only())
        .map_err(|_| unavailable())?;
    harw_fsutil::ensure_private_regular(&file).map_err(|_| unavailable())?;
    let before = file.metadata().map_err(|_| unavailable())?;
    if before.nlink() != 1 || before.len() > PROFILE_MAX_BYTES {
        return Err(unavailable());
    }
    let mut text = String::new();
    (&file)
        .take(PROFILE_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|_| unavailable())?;
    let after = file.metadata().map_err(|_| unavailable())?;
    if text.len() as u64 != before.len()
        || before.len() != after.len()
        || after.nlink() != 1
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || !harw_fsutil::same_file_at(dir.as_fd(), filename, &file).map_err(|_| unavailable())?
    {
        return Err(unavailable());
    }
    Ok(text)
}
