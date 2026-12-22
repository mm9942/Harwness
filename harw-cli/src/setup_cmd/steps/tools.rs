//! Enable one configured MCP server, or check the local side of all enabled
//! ones. No server is started or contacted and no credential is read.

use std::{fs::File, os::unix::fs::PermissionsExt as _, path::Path};

use harw_config::McpTransportToml;
use harw_types::ContentDigest;
use serde_json::{Value, json};

use crate::{
    mcp::{enable_server, is_complete, setup_server},
    setup_cmd::{
        flow::{
            Change, Effect, Evidence, Goal, Identifiers, LocalRequest, NO_IDENTIFIERS, PlanArgs,
            StepAdapter, exact, private_home,
        },
        journal::{Journal, Phase, Receipt},
        local::{CHANGED, Site, digest},
    },
};

use super::settle;

const NONE: &str = "Kein vollständiger aktiver MCP-Server konfiguriert. Mit harw mcp setup oder --server NAME einrichten.";

pub(in crate::setup_cmd) struct ToolsMcpStep;

struct Inventory {
    digest: ContentDigest,
    servers: Vec<Value>,
    complete: bool,
}

// Presence only. The program is never executed.
fn present(command: &str) -> bool {
    let program = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    let command = Path::new(command);
    if command.is_absolute() {
        return program(command);
    }
    command.components().count() == 1
        && std::env::var_os("PATH").is_some_and(|dirs| {
            std::env::split_paths(&dirs).any(|dir| dir.is_absolute() && program(&dir.join(command)))
        })
}

fn inventory(site: &Site, root: &File) -> Result<Inventory, String> {
    let document = site.document(root)?;
    let config = site.resolve(&document)?;
    let mut enabled: Vec<_> = config.mcps.values().filter(|mcp| mcp.enabled).collect();
    if enabled.is_empty() || !enabled.iter().all(|mcp| is_complete(mcp)) {
        return Err(NONE.into());
    }
    enabled.sort_by(|a, b| a.name.cmp(&b.name));
    let mut servers = Vec::new();
    let mut entries = Vec::new();
    let mut complete = true;
    for mcp in enabled {
        let program = match mcp.transport {
            McpTransportToml::Stdio => Some(mcp.command.as_deref().is_some_and(present)),
            McpTransportToml::StreamableHttp => None,
        };
        complete &= program != Some(false);
        entries.push((digest(mcp)?, program));
        servers.push(json!({
            "name":mcp.name, "transport":mcp.transport, "local_program_present":program,
        }));
    }
    Ok(Inventory {
        digest: digest(&(
            "harw.setup.tools/v1",
            site.revision(root, &document)?,
            entries,
        ))?,
        servers,
        complete,
    })
}

impl StepAdapter for ToolsMcpStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        Identifiers {
            server: None,
            ..NO_IDENTIFIERS
        }
        .check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        let root = private_home(root)?;
        let Some(name) = &args.server else {
            let found = inventory(site, root)?;
            return Ok(Change {
                before: found.digest,
                after: Some(found.digest),
                satisfied: false,
                preview: json!({
                    "operation":"check_enabled_mcp_servers", "servers":found.servers,
                    "starts_program":false, "network":false, "reads_credential":false,
                }),
            });
        };
        let server = setup_server(&site.home, name)?;
        let revision = site.revision(root, &site.document(root)?)?;
        Ok(Change {
            before: digest(&("harw.setup.mcp-server/v1", revision, server.digest))?,
            after: Some(server.enabled_digest),
            satisfied: server.enabled,
            preview: json!({
                "operation":"enable_mcp_server", "server":server.name,
                "transport":server.transport, "tools":server.tools,
                "has_credential_reference":server.has_credential_reference,
                "local_program_present":server.program.as_deref().map(present),
                "definition":server.digest, "activation":"next_start",
                "changes_other_fields":false, "network":false, "reads_credential":false,
            }),
        })
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(enable(site, args, receipt, deadline))
    }

    fn reconcile(
        &self,
        site: &Site,
        root: &File,
        args: &PlanArgs,
        receipt: &Receipt,
    ) -> Result<Option<Evidence>, String> {
        let Some(name) = &args.server else {
            return Ok(inventory(site, root)
                .ok()
                .filter(|found| Some(found.digest) == receipt.review.after)
                .map(|found| {
                    if found.complete {
                        Evidence::ToolsVerified
                    } else {
                        Evidence::LocalToolMissing
                    }
                }));
        };
        Ok(setup_server(&site.home, name)
            .ok()
            .filter(|server| server.enabled && Some(server.digest) == receipt.review.after)
            .map(|_| Evidence::McpServerEnabled))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (
                Phase::Verified,
                Evidence::McpServerEnabled | Evidence::ToolsVerified
            ) | (
                Phase::Blocked,
                Evidence::LocalToolMissing | Evidence::NotApplied
            )
        )
    }

    fn repeatable(&self) -> bool {
        true
    }

    // Whether one server or all of them were meant is not stored locally.
    fn local_identifiers(&self) -> bool {
        false
    }

    fn local_request(&self, _goal: Goal, _site: &Site, _root: &File) -> LocalRequest {
        Ok(None)
    }
}

async fn enable(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    settle(site, args, receipt, attempt(site, args, receipt, deadline))
}

fn attempt(site: &Site, args: &PlanArgs, receipt: &Receipt, deadline: i64) -> Result<(), String> {
    let review = &receipt.review;
    exact(site, args, review, deadline)?;
    let Some(name) = args.server.as_deref().filter(|_| !review.satisfied) else {
        return Ok(());
    };
    let server = setup_server(&site.home, name)?;
    if Some(server.enabled_digest) != review.after {
        return Err(CHANGED.into());
    }
    exact(site, args, review, deadline)?;
    enable_server(&site.home, name, server.digest)
}
