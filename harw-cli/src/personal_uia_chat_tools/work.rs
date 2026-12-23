//! Work in the background that the owner's message asks for. It becomes one
//! durable job through the same admission as a confirmed start from a device:
//! the separate right, the named projects and a pause of new work decide. The
//! model gets a handle and never a path or a result.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use harw_protocol::uia::{ASSISTANT_WORK_INSTRUCTION_BYTES, AssistantChatToolClass};
use harw_session_host::{
    HostError,
    uia_grants::{WorkRight, WorkStart},
};
use harw_tools::{JsonSchema, ToolCall, ToolSpec, schema_helpers::string_property};
use harw_types::{ContentDigest, ItemId};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Adapter, BAD_ARGUMENTS, Effect, Message, NOT_NOW, Reply, UsedTool,
    context::{Context, settled},
    parsed, tool,
};
use crate::{
    personal_uia_capabilities::activity::list::WorkTarget,
    personal_uia_grant::Target,
    personal_uia_tasks::{self, Admission, MessageSource, TaskReceipt, TaskSpec, TaskState},
};

const START: &str = "start_work";
const RUNS: &str = "The work runs in the background. There is no result yet, so do not claim one. The owner sees its progress in the work list.";
const UNKNOWN: &str = "The outcome is unknown. The work may have started, so do not repeat this request. The owner can look at the work list.";
const PAUSED: &str = "The owner paused new work or does not allow it. Nothing was started.";
const FAILED: &str = "The work could not be started now. Nothing was started.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Order {
    objective: String,
    project: String,
}

pub(super) struct Work {
    context: Arc<Context>,
    message: Message,
}

impl Work {
    pub(super) fn new(context: &Arc<Context>, message: &Message) -> Self {
        Self {
            context: Arc::clone(context),
            message: message.clone(),
        }
    }

    /// Looks up the public key of the host, so it runs outside every lock.
    fn target(&self) -> Option<Target> {
        let context = &self.context;
        let source = &context.source;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let target = runtime
            .block_on(Target::open(
                &source.home,
                &context.member.device,
                Some(source.instance.key.instance_id.as_str()),
            ))
            .ok()?;
        let same = target.profile_name() == source.profile
            && target.remote_dir() == source.remote
            && *target.member() == context.member
            && *target.record() == context.record
            && target
                .directory_identity()
                .is_ok_and(|identity| identity == source.identity);
        same.then_some(target)
    }

    fn start(&self, Order { objective, project }: Order) -> Reply {
        if objective.trim().is_empty() || objective.len() > ASSISTANT_WORK_INSTRUCTION_BYTES {
            return Reply::refused(BAD_ARGUMENTS);
        }
        let context = &self.context;
        if !context.allows(AssistantChatToolClass::Work) {
            return Reply::refused(NOT_NOW);
        }
        let Ok(projects) = projects(context) else {
            return Reply::refused(NOT_NOW);
        };
        let Some(workspace) = place(projects, &project) else {
            return Reply::refused(BAD_ARGUMENTS);
        };
        if context.catalog.require_new_work(&context.record).is_err() {
            return Reply::refused(PAUSED);
        }
        let Some(target) = self.target().map(Arc::new) else {
            return Reply::refused(FAILED);
        };
        let thread = self.message.thread.as_ref().map(|thread| thread.as_str());
        let id = request_id(&self.message.id, thread, &project, &objective);
        let admitted = personal_uia_tasks::admit(
            &target,
            &MessageSource {
                message: self.message.id.clone(),
                digest: self.message.digest,
                thread: thread.map(str::to_owned),
            },
            &TaskSpec {
                objective,
                workspace,
            },
            &id,
            &|effect| {
                // Decided again, because everything above ran without a lock.
                if !context.allows(AssistantChatToolClass::Work) {
                    return Err(HostError::Revoked);
                }
                context.owner()?;
                // The effect runs at most once. Its own error is no reason to
                // ask for the right again.
                let mut ran = None;
                settled(|| {
                    context.grants.with_current_work_right(
                        &context.member,
                        context.revision,
                        context.expires_at,
                        &context.record,
                        WorkRight::Start,
                        &mut || {
                            if ran.is_none() {
                                ran = Some(effect());
                            }
                            Ok(())
                        },
                    )
                })?;
                ran.unwrap_or(Err(HostError::Revoked))
            },
        );
        match admitted {
            Ok(Admission::Receipt(receipt)) => self.receipt(&receipt),
            Ok(Admission::Conflict) => Reply::refused(FAILED),
            // The record of the request decides whether anything was written.
            // It is written before the job, so none means that nothing started.
            Err(_) => match personal_uia_tasks::receipt(&target, &id) {
                Ok(None) => Reply::refused(FAILED),
                Ok(Some(receipt)) => self.receipt(&receipt),
                Err(_) => Reply::unknown(UNKNOWN),
            },
        }
    }

    fn receipt(&self, receipt: &TaskReceipt) -> Reply {
        if receipt.state == TaskState::Unconfirmed {
            return Reply::unknown(UNKNOWN);
        }
        let work = WorkTarget::Driver {
            job: receipt.work.clone(),
        };
        // Without a handle the work still runs.
        let handle = work
            .handle(&self.context.record.instance)
            .map_or(Value::Null, Value::from);
        Reply::done(json!({"work": handle, "state": "admitted", "note": RUNS}))
    }
}

impl Adapter for Work {
    fn tool(&self) -> UsedTool {
        UsedTool::Work
    }

    fn effect(&self) -> Effect {
        Effect::Work
    }

    fn offered(&self) -> Vec<ToolSpec> {
        projects(&self.context)
            .ok()
            .and_then(|projects| spec(&projects))
            .into_iter()
            .collect()
    }

    fn call(&self, call: &ToolCall) -> Reply {
        parsed(call, |order| self.start(order))
    }
}

/// The projects where this device may start work now.
pub(super) fn projects(context: &Context) -> Result<Vec<WorkStart>, HostError> {
    context.owner()?;
    let control = settled(|| {
        context.grants.work_control(
            &context.member,
            context.revision,
            context.expires_at,
            &context.record,
        )
    })?;
    Ok(control.start)
}

/// The path behind a project name, only from the current grant.
fn place(projects: Vec<WorkStart>, name: &str) -> Option<PathBuf> {
    projects
        .into_iter()
        .find(|project| project.name == name)
        .map(|project| project.path)
}

/// The same work for the same message has one ID, so it exists only once,
/// also after a restart. Message IDs repeat between conversations, so a named
/// one is part of the ID.
fn request_id(message: &ItemId, thread: Option<&str>, project: &str, objective: &str) -> String {
    let start = match thread {
        None => json!(["harw.chat.work/v1", message, project, objective]),
        Some(thread) => json!(["harw.chat.work/v2", message, thread, project, objective]),
    }
    .to_string();
    format!("chat-{}", ContentDigest::of(start.as_bytes()))
}

/// None without a project. The names are the ones that the owner chose for
/// this device.
fn spec(projects: &[WorkStart]) -> Option<ToolSpec> {
    if projects.is_empty() {
        return None;
    }
    let project = JsonSchema {
        enum_values: Some(projects.iter().map(|project| json!(project.name)).collect()),
        ..string_property("The project where the work happens.")
    };
    Some(tool(
        START,
        "Start one bounded background job in a project, only if the owner's message clearly asks for this work. It returns a handle at once and no result. The job follows the owner's limits and asks for approvals there. Never claim a result.",
        BTreeMap::from([
            (
                "objective".to_owned(),
                string_property(
                    "What to do and when it is done, in plain text of at most 4096 bytes. The job sees only this text and the project.",
                ),
            ),
            ("project".to_owned(), project),
        ]),
        &["objective", "project"],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn projects() -> Vec<WorkStart> {
        ["site", "app"]
            .map(|name| WorkStart {
                name: name.to_owned(),
                path: PathBuf::from("/private").join(name),
            })
            .to_vec()
    }

    #[test]
    fn only_granted_projects_are_offered_and_no_path_is_shown() -> TestResult {
        assert!(spec(&[]).is_none());
        let ToolSpec::Function(spec) = spec(&projects()).ok_or("no tool")?;
        let schema = serde_json::to_value(&spec.parameters)?;
        assert_eq!(
            schema["properties"]["project"]["enum"],
            json!(["site", "app"])
        );
        assert_eq!(schema["required"], json!(["objective", "project"]));
        assert!(!schema.to_string().contains("private"));
        let path = PathBuf::from("/private/app");
        assert_eq!(place(projects(), "app"), Some(path));
        for name in ["/private/app", "App", ""] {
            assert!(place(projects(), name).is_none());
        }
        Ok(())
    }

    #[test]
    fn a_request_is_stable_for_one_message_and_objective() {
        let (one, two) = (ItemId::new(), ItemId::new());
        let first = request_id(&one, None, "site", "Build");
        assert_eq!(first, request_id(&one, None, "site", "Build"));
        // An earlier version already stored this one.
        let stored = json!(["harw.chat.work/v1", one, "site", "Build"]).to_string();
        let stored = ContentDigest::of(stored.as_bytes());
        assert_eq!(first, format!("chat-{stored}"));
        let named = request_id(&one, Some("holiday"), "site", "Build");
        assert_eq!(named, request_id(&one, Some("holiday"), "site", "Build"));
        assert_ne!(named, request_id(&one, Some("work"), "site", "Build"));
        for other in [
            request_id(&two, None, "site", "Build"),
            request_id(&one, None, "app", "Build"),
            request_id(&one, None, "site", "Test"),
            named,
        ] {
            assert_ne!(first, other);
        }
        assert!(first.len() <= 96);
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
    }
}
