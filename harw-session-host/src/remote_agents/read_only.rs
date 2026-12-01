//! The remote readonly provider uses kernel-contained file descriptor opens.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::Arc;

use harw_authority::{Permission, PermissionSet, WorkspaceRegistration, WorkspaceRegistry};
use harw_tools::{
    AdditionalProperties, FunctionToolSpec, JsonSchema, JsonSchemaType, ToolCall,
    ToolExecutionContext, ToolExecutorFuture, ToolName, ToolOutput, ToolSpec, ToolsError,
};
use harw_types::{NodeId, TenantId, WorkspaceId, cancel::CancelToken};
use rustix::fs::{Dir, Mode, OFlags, ResolveFlags, openat2};
use serde_json::{Value, json};

use crate::tool_host::{StandaloneReadOnlyExecutor, StandaloneToolAuthority};
use crate::{
    HostError, ToolHost, ToolRegistration, WorkspaceGatewaySandbox, WorkspaceSandboxConfig,
};

const MAX_FILE_BYTES: usize = 16 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_SCANNED_ENTRIES: usize = 512;
const MAX_PATH_BYTES: usize = 1024;

type Roots = HashMap<(TenantId, WorkspaceId), File>;

/// The only mounted roots are `<private_state>/agent-tool-exports/<tenant>/<workspace>`.
/// Startup pins their descriptors and fails if strict Linux containment is unavailable.
pub fn compose(
    private_state: &Path,
    node: &NodeId,
    scopes: impl IntoIterator<Item = (TenantId, WorkspaceId)>,
) -> Result<ToolHost, HostError> {
    let root = private_state.join("agent-tool-exports");
    let state = File::from(harw_fsutil::open_dir_nofollow(private_state)?);
    harw_fsutil::ensure_owned_directory(&state)?;
    let base = export_entry(&state, Path::new("agent-tool-exports"))?;
    harw_fsutil::ensure_owned_directory(&base)?;
    let scopes: HashSet<_> = scopes.into_iter().collect();
    let Some((default_tenant, default_workspace)) = scopes.iter().next().cloned() else {
        return Err(HostError::Denied(
            "no agent workspace exports configured".into(),
        ));
    };
    let mut registrations = Vec::new();
    let mut opened = HashMap::new();
    for (tenant, workspace) in scopes {
        let tenant_dir = label_path(tenant.as_str())?;
        let tenant_handle = export_entry(&base, tenant_dir)?;
        harw_fsutil::ensure_owned_directory(&tenant_handle)?;
        let workspace_dir = label_path(workspace.as_str())?;
        let handle = export_entry(&tenant_handle, workspace_dir)?;
        harw_fsutil::ensure_owned_directory(&handle)?;
        registrations.push(WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: root.join(tenant_dir).join(workspace_dir),
        });
        opened.insert((tenant, workspace), handle);
    }
    let registry = WorkspaceRegistry::build(&root, registrations)
        .map_err(|_| HostError::Denied("agent workspace registry unavailable".into()))?;
    let sandbox = WorkspaceGatewaySandbox::new(
        WorkspaceSandboxConfig {
            registry,
            permissions: PermissionSet::from_policy([Permission::ReadWorkspace]),
            default_tenant,
            default_workspace,
        },
        true,
    );
    let roots = Arc::new(opened);
    ToolHost::builder(Arc::new(sandbox))
        .node(node.as_str())
        .tool(ExportTool::Read.registration(roots.clone()))
        .tool(ExportTool::List.registration(roots))
        .build()
}

fn label_path(value: &str) -> io::Result<&Path> {
    let path = Path::new(value);
    if value.is_empty()
        || value.starts_with('.')
        || value.len() > 64
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    {
        return Err(io::Error::other("invalid export workspace label"));
    }
    Ok(path)
}

fn export_entry(root: &File, relative: &Path) -> io::Result<File> {
    if relative.as_os_str().len() > MAX_PATH_BYTES || relative.as_os_str().is_empty()
        || (relative != Path::new(".") && !relative.components().all(|component| {
            matches!(component, Component::Normal(name) if !name.as_encoded_bytes().starts_with(b"."))
        }))
    {
        return Err(io::Error::other("path outside the readonly export"));
    }
    Ok(File::from(openat2(
        root,
        relative,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH
            | ResolveFlags::NO_SYMLINKS
            | ResolveFlags::NO_MAGICLINKS
            | ResolveFlags::NO_XDEV,
    )?))
}

fn check_effect(current: &impl Fn() -> bool) -> io::Result<()> {
    if current() {
        Ok(())
    } else {
        Err(io::Error::other("readonly export authority retired"))
    }
}

/// Re-open the exact pinned inode for reading. Check type before any open
/// that could read from a device. Reject all multiply linked regular files.
fn data_fd(entry: &File, directory: bool, current: &impl Fn() -> bool) -> io::Result<File> {
    let metadata = entry.metadata()?;
    if directory && !metadata.is_dir()
        || !directory && (!metadata.is_file() || metadata.nlink() != 1)
    {
        return Err(io::Error::other("unsupported readonly entry"));
    }
    check_effect(current)?;
    let opened = File::open(format!("/proc/self/fd/{}", entry.as_raw_fd()))?;
    let checked = opened.metadata()?;
    if checked.dev() != metadata.dev()
        || checked.ino() != metadata.ino()
        || !directory && checked.nlink() != 1
    {
        return Err(io::Error::other("readonly entry changed"));
    }
    Ok(opened)
}

fn read_export(entry: &File, current: &impl Fn() -> bool) -> io::Result<Value> {
    let fd = data_fd(entry, false, current)?;
    let mut limited = fd.take((MAX_FILE_BYTES + 1) as u64);
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        check_effect(current)?;
        let count = limited.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    check_effect(current)?;
    let truncated = bytes.len() > MAX_FILE_BYTES;
    bytes.truncate(MAX_FILE_BYTES);
    Ok(json!({ "text": String::from_utf8_lossy(&bytes), "truncated": truncated }))
}

fn list_export(directory: &File, current: &impl Fn() -> bool) -> io::Result<Value> {
    let fd = data_fd(directory, true, current)?;
    let mut names = BTreeSet::new();
    let mut truncated = false;
    check_effect(current)?;
    let mut items = Dir::read_from(&fd)?.enumerate();
    loop {
        check_effect(current)?;
        let Some((index, item)) = items.next() else {
            break;
        };
        if index >= MAX_SCANNED_ENTRIES || names.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let item = item?;
        let Ok(name) = item.file_name().to_str() else {
            continue;
        };
        if name.starts_with('.') || name.chars().any(|c| c.is_control()) {
            continue;
        }
        check_effect(current)?;
        let Ok(child) = export_entry(directory, Path::new(name)) else {
            continue;
        };
        let Ok(metadata) = child.metadata() else {
            continue;
        };
        if metadata.is_dir() || (metadata.is_file() && metadata.nlink() == 1) {
            names.insert(name.to_owned());
        }
    }
    check_effect(current)?;
    Ok(json!({ "entries": names, "truncated": truncated }))
}

#[derive(Clone, Copy)]
enum ExportTool {
    Read,
    List,
}

impl ExportTool {
    fn registration(self, roots: Arc<Roots>) -> ToolRegistration {
        let (name, description) = match self {
            Self::Read => (
                "fs.read",
                "Read up to 16 KiB of a regular file in this remote readonly export.",
            ),
            Self::List => (
                "fs.list",
                "List up to 128 visible entries in this remote readonly export.",
            ),
        };
        let parameters = JsonSchema {
            schema_type: Some(JsonSchemaType::Object),
            properties: Some(BTreeMap::from([("path".into(), JsonSchema {
                schema_type: Some(JsonSchemaType::String),
                description: Some("Relative export path. Hidden components, links, mounts, and escaping paths are refused. Use '.' to list the root.".into()),
                ..JsonSchema::default()
            })])),
            required: Some(vec!["path".into()]),
            additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
            ..JsonSchema::default()
        };
        let spec = ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new(name),
            description: description.into(),
            parameters,
            strict: true,
        });
        ToolRegistration::standalone_readonly(spec, Arc::new(ExportExecutor { tool: self, roots }))
    }
}

struct ExportExecutor {
    tool: ExportTool,
    roots: Arc<Roots>,
}

impl StandaloneReadOnlyExecutor for ExportExecutor {
    fn execute<'a>(
        &'a self,
        context: &'a ToolExecutionContext,
        call: &'a ToolCall,
        authority: StandaloneToolAuthority,
    ) -> ToolExecutorFuture<'a> {
        Box::pin(async move {
            if !context
                .sandbox()
                .permissions()
                .contains(Permission::ReadWorkspace)
            {
                return Ok(ToolOutput::error("readonly workspace permission required"));
            }
            let workspace = context.sandbox().workspace();
            let key = (workspace.tenant().clone(), workspace.workspace().clone());
            let path = call
                .arguments
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolsError::InvalidArguments {
                    name: call.name.as_str().into(),
                    reason: "path is required".into(),
                })?
                .to_owned();
            let roots = self.roots.clone();
            let cancel = context.cancel().cloned();
            let tool = self.tool;
            let lifetime = context.lifetime_guard().cloned();
            let result = tokio::task::spawn_blocking(move || {
                let _lifetime = lifetime;
                let current = || {
                    !cancel.as_ref().is_some_and(CancelToken::is_cancelled)
                        && authority.is_current()
                };
                check_effect(&current)?;
                let root = roots
                    .get(&key)
                    .ok_or_else(|| io::Error::other("export unavailable"))?;
                let entry = export_entry(root, Path::new(&path))?;
                match tool {
                    ExportTool::Read => read_export(&entry, &current),
                    ExportTool::List => list_export(&entry, &current),
                }
            })
            .await;
            match result {
                Ok(Ok(value)) => Ok(ToolOutput::json(value)),
                _ => Ok(ToolOutput::error("readonly export entry unavailable")),
            }
        })
    }
}

#[cfg(test)]
#[path = "read_only_tests.rs"]
mod tests;
