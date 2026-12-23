//! The workspace folder the owner offers to the on-device assistant.
//!
//! The choice belongs to the process: the Onion connection and the on-device
//! host are two cores. It lives in memory only and ends with the Onion
//! connection it was made on. Every call dials once with the same pinned
//! grant and is never repeated.

use std::sync::{Arc, LazyLock};

use harw_local_host::ext::{ToolExecutionContext, ToolExecutorFuture, ToolOutput, ToolsError};
use harw_local_host::remote_folder::{FolderStatus, FolderTarget, RemoteFolder, RemoteFolderChoice};
use harw_types::cancel::CancelToken;
use harwness_sdk::WorkspaceAgentTarget;

use super::{
    Error, MobileAgentWorkspace, MobileWorkspaceSource, MobileWorkspaceTools, Owner, Result,
    display_safe, read_once,
};

/// What one call may bring into the model's context.
const MAX_MODEL: usize = 32 * 1024;

static AGENT_FOLDER: LazyLock<RemoteFolderChoice> = LazyLock::new(RemoteFolderChoice::default);

/// The choice the on-device host reads.
pub(crate) fn local_agent_folder() -> RemoteFolderChoice {
    AGENT_FOLDER.clone()
}

struct AgentFolder {
    /// Its own owner: closing the reader must not end the choice.
    owner: Arc<Owner>,
    target: WorkspaceAgentTarget,
    source: FolderTarget,
    tools: MobileWorkspaceTools,
}

fn record(
    target: FolderTarget,
    read: bool,
    list_directory: bool,
    current: bool,
) -> MobileAgentWorkspace {
    MobileAgentWorkspace {
        source: MobileWorkspaceSource {
            gateway_node: target.gateway,
            gateway_fingerprint_hex: target.fingerprint_hex,
            session: target.session,
        },
        tools: MobileWorkspaceTools {
            read,
            list_directory,
        },
        current,
    }
}

/// The chosen folder, also after its connection has ended.
pub(super) fn selected() -> Option<MobileAgentWorkspace> {
    match local_agent_folder().status() {
        FolderStatus::Selected {
            target,
            reads,
            lists,
        } => Some(record(target, reads, lists, true)),
        FolderStatus::Ended { target } => Some(record(target, false, false, false)),
        FolderStatus::None | FolderStatus::Connecting | FolderStatus::Failed(_) => None,
    }
}

/// Connects once to learn the granted tools and offers them to the assistant.
/// It replaces an earlier choice.
pub(super) async fn select(
    reviewed: &Owner,
    target: &WorkspaceAgentTarget,
    source: &MobileWorkspaceSource,
) -> Result<MobileAgentWorkspace> {
    reviewed.check()?;
    let owner = Arc::new(Owner {
        runtime: reviewed.runtime.clone(),
        shared: Arc::clone(&reviewed.shared),
        link: Arc::clone(&reviewed.link),
        profile: reviewed.profile.clone(),
        route: reviewed.route.clone(),
        local: reviewed.local.clone(),
        human: reviewed.human.clone(),
        stop: reviewed.link.stop.child_token(),
    });
    let permit = owner.visit_permit()?;
    let choice = local_agent_folder();
    let cancel = CancelToken::new();
    // Dropped on every early return, which leaves nothing chosen.
    let ticket = choice.begin(cancel.clone());
    let probe = {
        let owner = Arc::clone(&owner);
        let target = target.clone();
        async move {
            let _permit = permit;
            let (_connection, tools) = owner.dial(&target).await?;
            Ok::<_, Error>(tools)
        }
    };
    let tools = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::SourceChanged),
        tools = owner.run(probe) => tools?,
    };
    if !tools.read && !tools.list_directory {
        return Err(Error::Denied);
    }
    let folder = Arc::new(AgentFolder {
        owner: Arc::clone(&owner),
        target: target.clone(),
        source: FolderTarget {
            gateway: source.gateway_node.clone(),
            fingerprint_hex: source.gateway_fingerprint_hex.clone(),
            session: source.session.clone(),
        },
        tools: tools.clone(),
    });
    if !ticket.finish(Ok(folder)) {
        return Err(Error::SourceChanged);
    }
    // Only the two signals: the watch must not keep the ended owner alive.
    let stop = owner.stop.clone();
    let lifetime = owner.route.lifetime.clone();
    owner.runtime.spawn(async move {
        tokio::select! {
            () = stop.cancelled() => {}
            () = lifetime.retired() => {}
        }
        let _ = local_agent_folder().status();
    });
    Ok(MobileAgentWorkspace {
        source: source.clone(),
        tools,
        current: true,
    })
}

fn failed(error: Error) -> ToolsError {
    ToolsError::ExecutionFailed(error.to_string())
}

impl RemoteFolder for AgentFolder {
    fn target(&self) -> &FolderTarget {
        &self.source
    }

    fn reads(&self) -> bool {
        self.tools.read
    }

    fn lists(&self) -> bool {
        self.tools.list_directory
    }

    fn is_current(&self) -> bool {
        self.owner.check().is_ok()
    }

    fn call<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        directory: bool,
        path: &'a str,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            let granted = if directory {
                self.tools.list_directory
            } else {
                self.tools.read
            };
            if !granted {
                return Err(failed(Error::Denied));
            }
            if path.len() > 4096 || !path.chars().all(display_safe) {
                return Err(failed(Error::InvalidPath));
            }
            let permit = self.owner.visit_permit().map_err(|_| {
                ToolsError::ExecutionFailed("another read of a workspace is running".to_owned())
            })?;
            let attempt = {
                let owner = Arc::clone(&self.owner);
                let target = self.target.clone();
                let path = path.to_owned();
                async move {
                    let _permit = permit;
                    let (connection, _tools) = owner.dial(&target).await?;
                    read_once(connection, &path, directory, MAX_MODEL).await
                }
            };
            let cancelled = async {
                match context.cancel() {
                    Some(cancel) => cancel.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let result = tokio::select! {
                biased;
                () = cancelled => return Err(ToolsError::Cancelled),
                result = self.owner.run(attempt) => result,
            };
            match result {
                Ok(read) => Ok(ToolOutput::json(serde_json::json!({
                    "text": read.text,
                    "truncated": read.truncated,
                }))),
                Err(error) => {
                    if error == Error::Denied {
                        self.retire();
                    }
                    Err(failed(error))
                }
            }
        })
    }

    fn retire(&self) {
        self.owner.stop.cancel();
    }
}
