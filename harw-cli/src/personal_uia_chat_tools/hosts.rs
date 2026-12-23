//! The owner's hosts: approved files and commands, as two classes.
//!
//! Every right is the one of the device that sent the message. Who that is
//! comes only from its authenticated membership, and each message gets a port
//! of its own, a confirmation too. The host decides about every request again.
//!
//! Reading runs at once. Each change, copy and command is only prepared, and
//! the owner confirms it after a complete preview, whatever approval mode
//! another client uses. A free shell line starts only as exactly the one that
//! the owner confirmed. A copy can also take a file that is attached to the main
//! conversation; the workspace is not reachable.
//!
//! Beyond the rules of the host, no name that starts with a dot or looks like a
//! credential is accepted or shown here.

use std::{
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_cloud_files::{FileEnd, HostPeer};
use harw_config::UiLanguage;
use harw_extension_api::contributors::ToolProvider as _;
use harw_protocol::uia::AssistantChatToolClass as Class;
use harw_tool_hosts::{
    Confirmation, HOSTS_COPY_TOOL, HOSTS_EDIT_TOOL, HOSTS_FIND_TOOL, HOSTS_LIST_TOOL,
    HOSTS_MANAGE_TOOL, HOSTS_PURGE_TOOL, HOSTS_READ_TOOL, HOSTS_RUN_TOOL, HOSTS_STATUS_TOOL,
    HOSTS_WRITE_TOOL, HostAction, HostFiles, HostQuestion, HostToolProvider, PlaceKind,
    QuestionPlace, confirming, expression_question, question,
};
use harw_tools::{ToolCall, ToolExecutionContext, ToolName, ToolOutput, ToolSpec};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, SessionId, ToolCallId, TurnId, WorkspaceId};
use serde_json::{Value, json};

use super::{
    Adapter, ENDED, EVIDENCE, Effect, MAX_RESULT_BYTES, NOT_NOW, Reply, UsedOutcome, UsedTool,
    When,
    confirm::{self, Act, Action, Confirm, Outcome, Prepared, Preview, block, visible},
    context::Context,
    fitting,
};
use crate::{
    host_files::{AttachedFile, Sender, attached_file, for_sender, own_commands, sender_note},
    personal_uia_grant::active_device,
};

/// Lines of one read, at most.
const MAX_LINES: u64 = 200;
/// Every argument that names a file or a folder.
const PATHS: [&str; 5] = ["path", "from_path", "to_path", "new_name", "attachment"];
const PREPARES: &str = "Here a call only prepares this. Nothing happens until the owner saw all of it and confirmed it in a new message. Prepare one action at a time.";
const ONE_SOURCE: &str = "Here a copy always goes to a host: give to_host, and either from_host or attachment. The workspace is not available here. Nothing was prepared.";
const NO_FILE: &str =
    "No file with this name is attached to this conversation. Nothing was prepared.";
const HIDDEN: &str = "Names that start with a dot or look like a credential are not available here. Nothing was done.";
const SHORTENED: &str = "The change is too large to show it to the owner completely. Nothing was prepared. Make smaller changes.";
const LONG_LINES: &str =
    "These lines are too long for one result. Start at another line, or give a smaller limit.";
const LONG_ROW: &str = "The result is too large to show it here. Ask for something smaller.";
/// Exactly the answer of the tool to an ID that nobody has.
const NO_JOB: &str = "hosts.status: No command or transfer has this id. Call hosts.status without id to see the recent ones.";

/// What the tools of this file need from the conversation and its device.
trait Access: Send + Sync {
    /// Whether the owner enabled the class and the device may still use it.
    fn allows(&self, class: Class) -> bool;

    /// Whether the assistant and the approving device are still the same.
    /// Reads files only.
    fn current(&self) -> bool;

    /// The newest file with exactly this name in the main conversation.
    fn attached(&self, name: &str) -> Option<AttachedFile>;

    /// A new view of the hosts with the right of the device. `commands` also
    /// asks for its commands, which waits, so the offer never does it. A copy
    /// can take only `attached` from the conversation.
    fn hosts(
        &self,
        class: Class,
        commands: bool,
        attached: Option<AttachedFile>,
    ) -> Option<Arc<dyn HostFiles>>;

    /// A place without any right in a workspace.
    fn place(&self) -> Option<ToolExecutionContext>;
}

/// The device that sent the message.
struct Own(Arc<Context>);

impl Access for Own {
    fn allows(&self, class: Class) -> bool {
        self.0.allows(class) && self.0.owner().is_ok()
    }

    fn current(&self) -> bool {
        let context = &self.0;
        context.current().is_ok()
            && active_device(&context.source.remote, &context.member).is_ok()
            && context.owner().is_ok()
    }

    fn attached(&self, name: &str) -> Option<AttachedFile> {
        // A project conversation never reaches the files of the main one.
        if self.0.thread.is_some() {
            return None;
        }
        attached_file(&self.0.source.instance, &self.0.instance_dir, name)
    }

    fn hosts(
        &self,
        class: Class,
        commands: bool,
        attached: Option<AttachedFile>,
    ) -> Option<Arc<dyn HostFiles>> {
        let (home, member) = (&self.0.source.home, &self.0.member);
        // Without a key nobody can say whose right it would be.
        if member.key_fingerprint == [0; 32] {
            return None;
        }
        let peer = HostPeer {
            tenant: member.tenant.as_str().to_owned(),
            device: member.device.as_str().to_owned(),
            end: FileEnd {
                node: member.node.clone(),
                fingerprint: member.key_fingerprint,
            },
        };
        let port = if commands {
            wait(own_commands(home, &peer)).flatten()
        } else {
            None
        };
        let (sender, owner) = (Self(Arc::clone(&self.0)), Arc::clone(&self.0));
        for_sender(
            home,
            Sender {
                peer,
                current: Arc::new(move || {
                    sender.current()
                        && sender.allows(class)
                        && (!commands || sender.allows(Class::HostCommands))
                }),
                owner: Arc::new(move || owner.owner().is_ok()),
                commands: port,
            },
            attached,
        )
    }

    fn place(&self) -> Option<ToolExecutionContext> {
        let tenant = &self.0.member.tenant;
        let workspace = WorkspaceId::try_from_str("personal-chat").ok()?;
        let registry = WorkspaceRegistry::build(
            &self.0.instance_dir,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from("."),
            }],
        )
        .ok()?;
        let binding = registry.resolve(tenant, &workspace).ok()?;
        Some(ToolExecutionContext::new(
            SessionId::new(),
            TurnId::new(),
            SandboxSpec::from_resolved(binding, PermissionSet::empty()),
        ))
    }
}

/// Runs async work of the hosts from a blocking thread of the gateway. None
/// without its runtime.
fn wait<F: Future>(work: F) -> Option<F::Output> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(runtime.block_on(work))
}

/// Reading and preparing are separate, because they exclude other tools
/// differently. Both classes can list the hosts and the state of their work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Reads,
    Changes,
    CommandReads,
    Commands,
}

impl Part {
    const ALL: [Self; 4] = [
        Self::Reads,
        Self::Changes,
        Self::CommandReads,
        Self::Commands,
    ];

    fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Reads => &[
                HOSTS_LIST_TOOL,
                HOSTS_FIND_TOOL,
                HOSTS_READ_TOOL,
                HOSTS_STATUS_TOOL,
            ],
            Self::Changes => &[
                HOSTS_EDIT_TOOL,
                HOSTS_WRITE_TOOL,
                HOSTS_MANAGE_TOOL,
                HOSTS_PURGE_TOOL,
                HOSTS_COPY_TOOL,
            ],
            Self::CommandReads => &[HOSTS_LIST_TOOL, HOSTS_STATUS_TOOL],
            Self::Commands => &[HOSTS_RUN_TOOL],
        }
    }

    fn class(self) -> Class {
        match self {
            Self::Reads | Self::Changes => Class::HostFiles,
            Self::CommandReads | Self::Commands => Class::HostCommands,
        }
    }

    fn prepares(self) -> bool {
        matches!(self, Self::Changes | Self::Commands)
    }
}

struct Hosts {
    access: Arc<dyn Access>,
    confirm: Arc<Confirm>,
    part: Part,
    /// A result of this turn shows something of the other class too.
    both: AtomicBool,
}

pub(super) fn adapters(
    context: &Arc<Context>,
    confirm: &Arc<Confirm>,
) -> impl Iterator<Item = Arc<dyn Adapter>> {
    let access: Arc<dyn Access> = Arc::new(Own(Arc::clone(context)));
    let confirm = Arc::clone(confirm);
    Part::ALL
        .into_iter()
        .map(move |part| -> Arc<dyn Adapter> { Arc::new(Hosts::new(&access, &confirm, part)) })
}

impl Hosts {
    fn new(access: &Arc<dyn Access>, confirm: &Arc<Confirm>, part: Part) -> Self {
        Self {
            access: Arc::clone(access),
            confirm: Arc::clone(confirm),
            part,
            both: AtomicBool::new(false),
        }
    }

    /// Whether the call may show files and commands.
    fn shows(&self) -> (bool, bool) {
        (
            self.access.allows(Class::HostFiles),
            self.access.allows(Class::HostCommands),
        )
    }

    fn read(&self, call: &ToolCall) -> Reply {
        let mixed = matches!(call.name.as_str(), HOSTS_LIST_TOOL | HOSTS_STATUS_TOOL);
        let before = self.shows();
        let commands = mixed && before.1;
        let Some(hosts) = self.access.hosts(self.part.class(), commands, None) else {
            return Reply::refused(NOT_NOW);
        };
        let run = |call: &ToolCall| self.execute(&hosts, call);
        let read = match call.name.as_str() {
            HOSTS_READ_TOOL => page(call, run),
            _ => run(call),
        };
        // What was read counts only for what is still allowed.
        let after = self.shows();
        let (files, commands) = (before.0 && after.0, commands && after.1);
        let allowed = match self.part.class() {
            Class::HostCommands => commands,
            _ => files,
        };
        if !allowed || !self.access.current() {
            return Reply::refused(ENDED);
        }
        let shown = read.and_then(|value| match call.name.as_str() {
            _ if !value.is_object() => Err(NOT_NOW.to_owned()),
            HOSTS_LIST_TOOL => listed(value, files, commands),
            HOSTS_STATUS_TOOL => {
                let one = call.arguments.get("id").is_some_and(|id| !id.is_null());
                states(value, one, files, commands)
            }
            HOSTS_FIND_TOOL => found(value),
            _ => Ok(value),
        });
        match shown {
            Ok(value) => {
                if mixed && files && commands {
                    self.both.store(true, Ordering::SeqCst);
                }
                Reply::done(marked(value))
            }
            Err(text) => Reply::refused(&text),
        }
    }

    /// Runs one tool. An error can come after an effect.
    fn execute(&self, hosts: &Arc<dyn HostFiles>, call: &ToolCall) -> Result<Value, String> {
        let place = self.access.place().ok_or(NOT_NOW)?;
        execute(hosts, &place, call)
    }

    /// The attachment that a copy names. An error if there is no such file.
    fn attached(&self, call: &ToolCall) -> Result<Option<AttachedFile>, &'static str> {
        if call.name.as_str() != HOSTS_COPY_TOOL {
            return Ok(None);
        }
        match call.arguments.get("attachment") {
            None | Some(Value::Null) => Ok(None),
            Some(name) => name
                .as_str()
                .and_then(|name| self.access.attached(name))
                .map(Some)
                .ok_or(NO_FILE),
        }
    }

    fn prepare(&self, call: &ToolCall) -> Reply {
        let attached = match self.attached(call) {
            Ok(attached) => attached,
            Err(text) => return Reply::refused(text),
        };
        let class = self.part.class();
        let Some(hosts) = self.access.hosts(class, self.runs(), attached.clone()) else {
            return Reply::refused(NOT_NOW);
        };
        let question = match asked(&hosts, call) {
            Ok(question) => question,
            Err(text) => return Reply::refused(&text),
        };
        if question
            .changes
            .as_ref()
            .is_some_and(|changes| changes.shortened)
        {
            return Reply::refused(SHORTENED);
        }
        if !self.access.allows(class) {
            return Reply::refused(ENDED);
        }
        let language = self.confirm.language();
        let mut preview = preview(language, &question, attached.as_ref());
        preview.notes.extend(if_taken(language, call));
        self.confirm.prepare(
            Action::Host {
                tool: call.name.as_str().to_owned(),
                arguments: call.arguments.clone(),
                question: digest(&question, attached.as_ref()),
            },
            &preview,
        )
    }

    fn runs(&self) -> bool {
        self.part == Part::Commands
    }

    /// Everything of a confirmed action but its effect, with a new port.
    fn checked(&self, tool: &str, arguments: &Value, shown: ContentDigest) -> Result<Act, String> {
        let language = self.confirm.language();
        let class = self.part.class();
        let allowed = || self.access.allows(class) && self.access.current();
        let not_possible = || confirm::not_possible(language);
        let call = ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(tool),
            arguments: arguments.clone(),
        };
        if !allowed() || refusal(&call).is_some() {
            return Err(not_possible());
        }
        // Of the same name another file can be the newest one by now.
        let attached = self.attached(&call).map_err(|_| confirm::ended(language))?;
        let hosts = self
            .access
            .hosts(class, self.runs(), attached.clone())
            .ok_or_else(not_possible)?;
        let place = self.access.place().ok_or_else(not_possible)?;
        let question = asked(&hosts, &call).map_err(|text| refused(language, &text))?;
        if digest(&question, attached.as_ref()) != shown {
            return Err(confirm::ended(language));
        }
        // The owner confirmed this line on this host, with this account and
        // folder, and no other one.
        let hosts = confirming(
            hosts,
            Arc::new(move |_, proposal| {
                if expression_question(proposal) == question {
                    Confirmation::Confirmed
                } else {
                    Confirmation::Declined
                }
            }),
        );
        if !allowed() {
            return Err(not_possible());
        }
        Ok(Box::new(move || {
            match execute(&hosts, &place, &call) {
                Ok(value) => Outcome {
                    text: done(language, call.name.as_str(), &value),
                    outcome: UsedOutcome::Done,
                },
                // The tool cannot say whether the host already did it.
                Err(text) => Outcome {
                    text: said(language, confirm::unknown(language), &text),
                    outcome: UsedOutcome::Unknown,
                },
            }
        }))
    }
}

impl Adapter for Hosts {
    fn tool(&self) -> UsedTool {
        match self.part.class() {
            Class::HostCommands => UsedTool::HostCommands,
            _ => UsedTool::HostFiles,
        }
    }

    fn effect(&self) -> Effect {
        if self.part.prepares() {
            Effect::Prepare
        } else {
            Effect::Read
        }
    }

    fn offered(&self) -> Vec<ToolSpec> {
        let class = self.part.class();
        if !self.access.allows(class) {
            return Vec::new();
        }
        // This view only describes the tools and is never asked.
        let Some(hosts) = self.access.hosts(class, false, None) else {
            return Vec::new();
        };
        let specs = HostToolProvider::new(hosts)
            .with_note(sender_note())
            .tools();
        specs
            .into_iter()
            .filter(|spec| self.part.tools().contains(&spec.name()))
            .map(|ToolSpec::Function(mut spec)| {
                if self.part.prepares() {
                    spec.description.push(' ');
                    spec.description.push_str(PREPARES);
                }
                ToolSpec::Function(spec)
            })
            .collect()
    }

    fn call(&self, call: &ToolCall) -> Reply {
        if !self.part.tools().contains(&call.name.as_str())
            || !self.access.allows(self.part.class())
        {
            return Reply::refused(NOT_NOW);
        }
        if let Some(text) = refusal(call) {
            return Reply::refused(text);
        }
        if self.part.prepares() {
            self.prepare(call)
        } else {
            self.read(call)
        }
    }

    fn still_allowed(&self, _: When) -> bool {
        let (files, commands) = if self.both.load(Ordering::SeqCst) {
            self.shows()
        } else {
            (true, true)
        };
        files && commands && self.access.current()
    }

    fn ready(&self, prepared: &Prepared) -> Option<Result<Act, String>> {
        match &prepared.action {
            Action::Host {
                tool,
                arguments,
                question,
            } if self.part.prepares() && self.part.tools().contains(&tool.as_str()) => {
                Some(self.checked(tool, arguments, *question))
            }
            _ => None,
        }
    }
}

fn execute(
    hosts: &Arc<dyn HostFiles>,
    place: &ToolExecutionContext,
    call: &ToolCall,
) -> Result<Value, String> {
    let executor = HostToolProvider::new(Arc::clone(hosts))
        .executor(&call.name)
        .ok_or(NOT_NOW)?;
    match wait(executor.execute(place, call)).ok_or(NOT_NOW)? {
        Ok(ToolOutput::Json { content }) => Ok(content),
        Ok(ToolOutput::Text { content }) => Ok(Value::String(content)),
        Ok(ToolOutput::Error { message }) => Err(message),
        Err(error) => Err(error.to_string()),
    }
}

/// What the tool itself would show a person about this call. No effect.
fn asked(hosts: &Arc<dyn HostFiles>, call: &ToolCall) -> Result<HostQuestion, String> {
    wait(question(&**hosts, call))
        .flatten()
        .unwrap_or_else(|| Err(NOT_NOW.to_owned()))
}

/// Why a call never reaches a host from here. The names of the host itself have
/// the same rule for hidden files, and this is a second one.
fn refusal(call: &ToolCall) -> Option<&'static str> {
    let given = |name: &str| {
        call.arguments
            .get(name)
            .is_some_and(|value| !value.is_null())
    };
    if call.name.as_str() == HOSTS_COPY_TOOL
        && (!given("to_host") || given("from_host") == given("attachment"))
    {
        return Some(ONE_SOURCE);
    }
    PATHS
        .into_iter()
        .filter_map(|name| call.arguments.get(name)?.as_str())
        .any(hidden)
        .then_some(HIDDEN)
}

/// Whether a part of this path is a dot file or looks like a credential, by the
/// same words as the rule of the host.
fn hidden(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| {
        let name = part.trim().to_lowercase();
        name.starts_with('.') || credential(&name)
    })
}

fn credential(name: &str) -> bool {
    const NAMES: [&str; 23] = [
        "harw",
        "harwness",
        "vault",
        "vaults",
        "secrets",
        "keyrings",
        "keychain",
        "private",
        "ssh",
        "gnupg",
        "wallet",
        "wallets",
        "keystore",
        "auth",
        "netrc",
        "shadow",
        "passwd",
        "kubeconfig",
        "authorized_keys",
        "known_hosts",
        "login data",
        "cookies",
        "local state",
    ];
    const PARTS: [&str; 10] = [
        "credential",
        "private_key",
        "private-key",
        "secret",
        "password",
        "token",
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
    ];
    const STARTS: [&str; 7] = [
        "auth.",
        "keyring.",
        "vault.",
        "wallet.",
        "keystore.",
        "env.",
        "harw-cloud-files.",
    ];
    const ENDS: [&str; 13] = [
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".kdbx",
        ".kdb",
        ".gpg",
        ".asc",
        ".jks",
        ".keystore",
        ".ppk",
        ".age",
        ".env",
    ];
    NAMES.contains(&name)
        || PARTS.iter().any(|part| name.contains(part))
        || STARTS.iter().any(|start| name.starts_with(start))
        || ENDS.iter().any(|end| name.ends_with(end))
}

fn size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

fn marked(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.insert("note".to_owned(), json!(EVIDENCE));
    }
    value
}

/// Whole lines that fit into one result. The text and its revision are never
/// cut: a page that is too large is read once more with fewer lines.
fn page(
    call: &ToolCall,
    read: impl Fn(&ToolCall) -> Result<Value, String>,
) -> Result<Value, String> {
    let mut call = call.clone();
    let limit = match call.arguments.get("limit") {
        None | Some(Value::Null) => Some(MAX_LINES),
        // The tool also takes a number as text, and zero for no limit.
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(limit) => limit.as_u64(),
    }
    .map(|limit| match limit {
        0 => MAX_LINES,
        limit => limit.min(MAX_LINES),
    });
    // The tool itself refuses arguments of another form.
    if let (Some(limit), Some(fields)) = (limit, call.arguments.as_object_mut()) {
        fields.insert("limit".to_owned(), json!(limit));
    }
    let value = read(&call)?;
    let large = size(&value);
    if large <= MAX_RESULT_BYTES {
        return Ok(value);
    }
    let line = |name: &str| value.get(name).and_then(Value::as_u64);
    let lines = match (line("first_line"), line("last_line")) {
        (Some(first), Some(last)) if last > first => last - first + 1,
        _ => return Err(LONG_LINES.to_owned()),
    };
    // Some room for lines that are longer than the others.
    let room = u64::try_from(MAX_RESULT_BYTES / 2).unwrap_or_default();
    let fewer = lines
        .saturating_mul(room)
        .checked_div(u64::try_from(large).unwrap_or(u64::MAX))
        .unwrap_or_default()
        .max(1);
    if let Some(fields) = call.arguments.as_object_mut() {
        fields.insert("limit".to_owned(), json!(fewer));
    }
    let value = read(&call)?;
    if size(&value) > MAX_RESULT_BYTES {
        return Err(LONG_LINES.to_owned());
    }
    Ok(value)
}

/// Adds a sentence to the hints of a result.
fn hint(value: &mut Value, text: &str) {
    let all = match value.get("hint").and_then(Value::as_str) {
        Some(earlier) => format!("{earlier} {text}"),
        None => text.to_owned(),
    };
    value["hint"] = json!(all);
}

/// Take the rows out, or nothing if the result has another form.
fn rows(value: &mut Value, name: &str) -> Vec<Value> {
    match value.get_mut(name).map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

/// Put back as many rows as fit. Returns whether some are missing.
fn put(value: &mut Value, name: &str, rows: Vec<Value>) -> Result<bool, String> {
    let (rows, shortened) = fitting(rows);
    // One row always stays, but it must fit too.
    if rows.first().is_some_and(|row| size(row) > MAX_RESULT_BYTES) {
        return Err(LONG_ROW.to_owned());
    }
    value[name] = Value::Array(rows);
    if shortened {
        value["shortened"] = json!(true);
        hint(
            value,
            "Some rows are missing here, because there are too many.",
        );
    }
    Ok(shortened)
}

/// Each class sees only its own part of a host.
fn listed(mut value: Value, files: bool, commands: bool) -> Result<Value, String> {
    let mut hosts = rows(&mut value, "hosts");
    for host in hosts.iter_mut().filter_map(Value::as_object_mut) {
        if !files {
            host.remove("exports");
        }
        if !commands {
            host.remove("profiles");
        }
    }
    put(&mut value, "hosts", hosts)?;
    if !(files && commands) {
        hint(
            &mut value,
            "Only what the owner enabled is shown: files and commands are enabled separately.",
        );
    }
    Ok(value)
}

/// `one` asks for a single ID. One that may not be shown looks like a missing
/// one.
fn states(mut value: Value, one: bool, files: bool, commands: bool) -> Result<Value, String> {
    let mut jobs = rows(&mut value, "jobs");
    let all = jobs.len();
    jobs.retain(|job| match job.get("kind").and_then(Value::as_str) {
        Some("command") => commands,
        Some("transfer") => files,
        _ => false,
    });
    if one && jobs.is_empty() {
        return Err(NO_JOB.to_owned());
    }
    if one {
        jobs.iter_mut().for_each(shorten);
    }
    let left_out = jobs.len() < all;
    put(&mut value, "jobs", jobs)?;
    if left_out {
        hint(
            &mut value,
            "Some rows are not shown, because files and commands are enabled separately.",
        );
    }
    Ok(value)
}

/// Shorten the output of a command until the row fits. The next offset then
/// points at the first byte that is missing.
fn shorten(job: &mut Value) {
    let mut room = MAX_RESULT_BYTES / 2;
    while size(job) > MAX_RESULT_BYTES && room > 256 {
        room /= 2;
        for name in ["stdout", "stderr"] {
            let Some(output) = job.get_mut(name) else {
                continue;
            };
            let Some(text) = output.get("text").and_then(Value::as_str) else {
                continue;
            };
            if text.len() <= room {
                continue;
            }
            let mut end = room;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let missing = text.len() - end;
            let kept = text[..end].to_owned();
            // Only in valid text does the shown length count the bytes of the
            // command. Otherwise the rest of this page stays missing.
            let exact = output.get("not_utf8").and_then(Value::as_bool) == Some(false);
            if exact
                && let Some(next) = output.get("next").and_then(Value::as_u64)
                && let Ok(missing) = u64::try_from(missing)
            {
                output["next"] = json!(next.saturating_sub(missing));
                output["more"] = json!(true);
            } else {
                output["part_missing"] = json!(true);
            }
            output["text"] = json!(kept);
        }
    }
}

fn found(mut value: Value) -> Result<Value, String> {
    let mut matches = rows(&mut value, "matches");
    let all = matches.len();
    matches.retain(|row| {
        row.get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| !hidden(path))
    });
    if matches.len() < all {
        value["left_out"] = json!(true);
        hint(&mut value, "Some names are withheld, without saying which.");
    }
    if put(&mut value, "matches", matches)? {
        value["complete"] = json!(false);
    }
    Ok(value)
}

/// Of everything that a preview can show, and of the content of the attachment.
/// A field that is added later must be named here.
fn digest(question: &HostQuestion, attached: Option<&AttachedFile>) -> ContentDigest {
    let HostQuestion {
        action,
        host,
        host_id,
        path,
        target,
        replaces,
        include_hidden,
        changes,
        account,
        profile,
        folder,
        command,
        permanent,
    } = question;
    let place = |place: &Option<QuestionPlace>| {
        place.as_ref().map(|QuestionPlace { kind, path }| {
            let kind = match kind {
                PlaceKind::Host { name, id, export } => json!([name, id, export]),
                PlaceKind::Workspace => json!("workspace"),
                PlaceKind::Attachment => json!("attachment"),
            };
            json!([kind, path])
        })
    };
    let changes = changes
        .as_ref()
        .map(|text| json!([text.diff, text.added, text.removed, text.shortened]));
    ContentDigest::of(
        json!({
            "version": "harw.chat.host-question/v1",
            "action": format!("{action:?}"),
            "host": host,
            "host_id": host_id,
            "path": place(path),
            "target": place(target),
            "replaces": replaces,
            "include_hidden": include_hidden,
            "changes": changes,
            "account": account,
            "profile": profile,
            "folder": folder,
            "command": command,
            "permanent": permanent,
            "attached": attached.map(|file| json!([file.digest(), file.size()])),
        })
        .to_string()
        .as_bytes(),
    )
}

fn action_name(language: UiLanguage, action: HostAction) -> &'static str {
    let (key, english) = match action {
        HostAction::EditFile => ("uia_chat_confirm.edit_file", "Change a file"),
        HostAction::CreateFile => ("uia_chat_confirm.create_file", "Create a file"),
        HostAction::CreateFolder => ("uia_chat_confirm.create_folder", "Create a folder"),
        HostAction::Rename => ("uia_chat_confirm.rename", "Rename"),
        HostAction::Move => ("uia_chat_confirm.move", "Move"),
        HostAction::Delete => ("uia_chat_confirm.delete", "Move to the trash"),
        HostAction::Restore => ("uia_chat_confirm.restore", "Restore from the trash"),
        HostAction::Purge => ("uia_chat_confirm.purge", "Delete for good"),
        HostAction::Copy => ("uia_chat_confirm.copy", "Copy"),
        HostAction::Run => ("uia_chat_confirm.run", "Run a command"),
    };
    tr_for(language, key, english)
}

/// Everything that the question holds, for the owner, and how large the
/// attachment is.
fn preview(
    language: UiLanguage,
    question: &HostQuestion,
    attached: Option<&AttachedFile>,
) -> Preview {
    let say = |key, english| tr_for(language, key, english).to_owned();
    let mut rows = vec![(
        say("uia_chat_confirm.action", "Action"),
        action_name(language, question.action).to_owned(),
    )];
    let named = |name: &str, id: &str| format!("{name} (ID {id})");
    let host = match (&question.host, &question.host_id) {
        (Some(name), Some(id)) => Some(named(name, id)),
        (name, id) => name.clone().or_else(|| id.clone()),
    };
    let mut row = |label: String, value: Option<String>| {
        rows.extend(value.map(|value| (label, value)));
    };
    row(say("uia_chat_confirm.host", "Host"), host);
    // The names of both hosts of a copy differ, so each place says its own.
    let place = |place: &QuestionPlace| match &place.kind {
        PlaceKind::Host { name, id, export } => (
            place.path.clone(),
            Some(format!("{export} @ {}", named(name, id))),
        ),
        PlaceKind::Workspace | PlaceKind::Attachment => (place.path.clone(), None),
    };
    if let Some(from) = &question.path {
        let (path, export) = place(from);
        row(say("uia_chat_confirm.export", "Shared folder"), export);
        let label = match from.kind {
            PlaceKind::Attachment => say("uia_chat_confirm.attachment", "Attachment"),
            PlaceKind::Host { .. } | PlaceKind::Workspace => say("uia_chat_confirm.path", "Path"),
        };
        row(label, Some(path));
    }
    row(
        say("uia_chat_confirm.size", "Size in bytes"),
        attached.map(|file| file.size().to_string()),
    );
    if let Some((path, export)) = question.target.as_ref().map(place) {
        row(
            say(
                "uia_chat_confirm.target_export",
                "Shared folder of the target",
            ),
            export,
        );
        row(say("uia_chat_confirm.target", "Target"), Some(path));
    }
    row(
        say("uia_chat_confirm.account", "Account"),
        question.account.clone(),
    );
    row(
        say("uia_chat_confirm.profile", "Profile"),
        question.profile.clone(),
    );
    row(
        say("uia_chat_confirm.folder", "Folder"),
        question.folder.clone(),
    );
    row(
        say("uia_chat_confirm.command", "Command"),
        question.command.clone(),
    );
    let mut notes = Vec::new();
    if question.replaces {
        notes.push(say(
            "uia_chat_confirm.replaces",
            "This replaces what is at the target.",
        ));
    }
    if question.include_hidden {
        notes.push(say(
            "uia_chat_confirm.include_hidden",
            "This also deletes hidden entries that this device cannot see.",
        ));
    }
    if question.permanent {
        notes.push(say("uia_chat_confirm.permanent", "This cannot be undone."));
    }
    Preview {
        title: say("uia_chat_confirm.host_title", "Do this on your host?"),
        rows,
        body: question.changes.as_ref().map(|changes| {
            (
                tr_args_for(
                    language,
                    "uia_chat_confirm.changes",
                    "Changed lines (+{added}, -{removed})",
                    &[
                        ("added", &changes.added.to_string()),
                        ("removed", &changes.removed.to_string()),
                    ],
                ),
                changes.diff.clone(),
            )
        }),
        notes,
    }
}

/// What a copy does with a taken name, if it neither stops nor replaces. The
/// question of the tool does not say it. In a folder it counts for each file.
fn if_taken(language: UiLanguage, call: &ToolCall) -> Option<String> {
    if call.name.as_str() != HOSTS_COPY_TOOL {
        return None;
    }
    let (key, english) = match call.arguments.get("if_exists")?.as_str()? {
        "skip" => (
            "uia_chat_confirm.if_skip",
            "Anything whose name is already taken at the target is not copied.",
        ),
        "keep_both" => (
            "uia_chat_confirm.if_keep_both",
            "If a name is already taken at the target, the copy gets another name.",
        ),
        _ => return None,
    };
    Some(tr_for(language, key, english).to_owned())
}

/// A copy and a command go on in the background, so only their start is known.
fn done(language: UiLanguage, tool: &str, value: &Value) -> String {
    let text = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .map(|text| visible(text, false))
    };
    if matches!(tool, HOSTS_COPY_TOOL | HOSTS_RUN_TOOL) {
        return tr_args_for(
            language,
            "uia_chat_confirm.started",
            "Started with the ID {id}. It continues in the background. Ask for its state later.",
            &[("id", &text("id").unwrap_or_else(|| "?".to_owned()))],
        );
    }
    let done = tr_for(language, "uia_chat_confirm.done", "Done on the host.");
    match text("trash_id") {
        Some(id) => format!(
            "{done} {}",
            tr_args_for(
                language,
                "uia_chat_confirm.trash_id",
                "To restore it later, use the ID {id}.",
                &[("id", &id)],
            )
        ),
        None => done.to_owned(),
    }
}

fn refused(language: UiLanguage, text: &str) -> String {
    said(language, confirm::not_possible(language), text)
}

/// The words of the tool are data and stay in a block.
fn said(language: UiLanguage, first: String, text: &str) -> String {
    format!(
        "{first}\n\n{}\n\n{}",
        tr_for(language, "uia_chat_confirm.said", "Message of the tool:"),
        block(&visible(text, true))
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use harw_protocol::{
        ToolCallResult,
        cloud_files::EntryKind,
        cloud_files_v2::{
            Change, ChangeResult, FileOrigin, FileRow, HostExport, RunMode, RunProfile,
        },
    };
    use harw_sealed_files::client::{HostError, SearchResult, TextPiece};
    use harw_tool_hosts::{
        CopyOrder, HostEntry, HostFail, HostFuture, HostJob, HostQuery, RunOrder,
    };
    use harw_types::{ItemId, TenantId};

    use super::{
        super::confirm::fixture::{Chat, TestResult},
        *,
    };

    /// One file on one host, or the same on a second one.
    struct State {
        /// The account of each profile, for one list of the hosts after the
        /// other. The last one stays.
        accounts: Vec<&'static str>,
        attachments: Vec<(&'static str, &'static str)>,
        /// The size of the attachment that the last view got.
        given: Option<u64>,
        text: String,
        version: u32,
        fail: bool,
        /// Every effect that was asked for.
        effects: Vec<&'static str>,
        /// How often a view of the hosts was opened, and with what.
        opened: Vec<(Class, bool)>,
        files: bool,
        commands: bool,
        current: bool,
    }

    struct Fake {
        state: Mutex<State>,
        root: tempfile::TempDir,
    }

    #[derive(Clone)]
    struct View(Arc<Fake>);

    impl View {
        fn new(text: &str) -> TestResult<Self> {
            Ok(Self(Arc::new(Fake {
                state: Mutex::new(State {
                    accounts: vec!["worker"],
                    attachments: Vec::new(),
                    given: None,
                    text: text.to_owned(),
                    version: 1,
                    fail: false,
                    effects: Vec::new(),
                    opened: Vec::new(),
                    files: true,
                    commands: true,
                    current: true,
                }),
                root: tempfile::tempdir()?,
            })))
        }

        fn state(&self) -> MutexGuard<'_, State> {
            self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn act(&self, effect: &'static str) -> Result<(), HostFail> {
            let mut state = self.state();
            state.effects.push(effect);
            if state.fail {
                Err(HostError::Invalid.into())
            } else {
                Ok(())
            }
        }
    }

    impl Access for View {
        fn allows(&self, class: Class) -> bool {
            let state = self.state();
            match class {
                Class::HostFiles => state.files,
                Class::HostCommands => state.commands,
                _ => false,
            }
        }

        fn current(&self) -> bool {
            self.state().current
        }

        fn attached(&self, name: &str) -> Option<AttachedFile> {
            let state = self.state();
            let (name, content) = state.attachments.iter().find(|(known, _)| *known == name)?;
            Some(AttachedFile::for_test(name, content.as_bytes()))
        }

        fn hosts(
            &self,
            class: Class,
            commands: bool,
            attached: Option<AttachedFile>,
        ) -> Option<Arc<dyn HostFiles>> {
            let mut state = self.state();
            state.opened.push((class, commands));
            state.given = attached.map(|file| file.size());
            Some(Arc::new(self.clone()))
        }

        fn place(&self) -> Option<ToolExecutionContext> {
            let (tenant, workspace) = (
                TenantId::try_from_str("acme").ok()?,
                WorkspaceId::try_from_str("chat").ok()?,
            );
            let registry = WorkspaceRegistry::build(
                self.0.root.path(),
                [WorkspaceRegistration {
                    tenant: tenant.clone(),
                    workspace: workspace.clone(),
                    root: PathBuf::from("."),
                }],
            )
            .ok()?;
            let binding = registry.resolve(&tenant, &workspace).ok()?;
            Some(ToolExecutionContext::new(
                SessionId::new(),
                TurnId::new(),
                SandboxSpec::from_resolved(binding, PermissionSet::empty()),
            ))
        }
    }

    fn entry(id: &str, name: &str, account: &str) -> HostEntry {
        let profile = |id: &str, mode| RunProfile {
            id: id.to_owned(),
            account: account.to_owned(),
            folders: vec!["project".to_owned()],
            mode,
            interpreter: None,
        };
        HostEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            online: Some(true),
            exports: Some(vec![HostExport {
                id: "e1".to_owned(),
                label: "home".to_owned(),
                absolute_path: None,
                writable: true,
                may_allow_writing: false,
            }]),
            profiles: Some(vec![
                profile(
                    "disk",
                    RunMode::Argv {
                        argv: vec!["/usr/bin/df".to_owned(), "-h".to_owned()],
                    },
                ),
                profile("shell", RunMode::Shell),
            ]),
        }
    }

    impl HostFiles for View {
        fn hosts(&self) -> HostFuture<'_, Vec<HostEntry>> {
            let account = {
                let mut state = self.state();
                if state.accounts.len() > 1 {
                    state.accounts.remove(0)
                } else {
                    state.accounts.first().copied().unwrap_or_default()
                }
            };
            Box::pin(async move {
                Ok(vec![
                    entry("h1", "server", account),
                    entry("h2", "laptop", account),
                ])
            })
        }

        fn find<'a>(&'a self, _: &'a str, _: &'a HostQuery) -> HostFuture<'a, SearchResult> {
            Box::pin(async {
                Ok(SearchResult {
                    matches: Vec::new(),
                    complete: true,
                    left_out: false,
                })
            })
        }

        fn stat<'a>(&'a self, _: &'a str, origin: &'a FileOrigin) -> HostFuture<'a, FileRow> {
            Box::pin(async move {
                let state = self.state();
                Ok(FileRow {
                    name: origin.path.clone(),
                    addressable: true,
                    kind: EntryKind::File,
                    size: Some(state.text.len() as u64),
                    revision: format!("v{}", state.version),
                })
            })
        }

        fn read_text<'a>(
            &'a self,
            _: &'a str,
            _: &'a FileOrigin,
            offset: u64,
        ) -> HostFuture<'a, TextPiece> {
            Box::pin(async move {
                let state = self.state();
                let from = usize::try_from(offset).map_err(|_| HostError::Invalid)?;
                let text = state.text.get(from..).ok_or(HostError::Invalid)?;
                Ok(TextPiece {
                    revision: format!("v{}", state.version),
                    digest: *ContentDigest::of(state.text.as_bytes()).as_bytes(),
                    size: state.text.len() as u64,
                    offset,
                    text: text.to_owned(),
                })
            })
        }

        fn change<'a>(&'a self, _: &'a str, change: &'a Change) -> HostFuture<'a, ChangeResult> {
            Box::pin(async move {
                self.act("change")?;
                Ok(ChangeResult {
                    change_id: change.change_id.clone(),
                    origin: Some(change.origin.clone()),
                    revision: Some("v9".to_owned()),
                    digest: None,
                    trash_id: Some("trash-1".to_owned()),
                })
            })
        }

        fn copy<'a>(&'a self, _: &'a ToolExecutionContext, _: CopyOrder) -> HostFuture<'a, String> {
            Box::pin(async move {
                self.act("copy")?;
                Ok("transfer-1".to_owned())
            })
        }

        fn run<'a>(&'a self, _: &'a str, _: RunOrder) -> HostFuture<'a, String> {
            Box::pin(async move {
                self.act("run")?;
                Ok("command-1".to_owned())
            })
        }

        fn status<'a>(
            &'a self,
            _: Option<&'a str>,
            _: u64,
            _: u64,
        ) -> HostFuture<'a, Vec<HostJob>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(),
            name: ToolName::new(name),
            arguments,
        }
    }

    fn runtime() -> TestResult<tokio::runtime::Runtime> {
        Ok(tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?)
    }

    fn part(view: &View, confirm: &Arc<Confirm>, part: Part) -> Hosts {
        let access: Arc<dyn Access> = Arc::new(view.clone());
        Hosts::new(&access, confirm, part)
    }

    fn run_disk() -> Value {
        json!({"host": "server", "profile": "disk", "argv": ["/usr/bin/df", "-h"]})
    }

    fn write_note() -> Value {
        json!({"host": "server", "path": "notes/a.txt", "content": "One\nTwo\n"})
    }

    /// Prepares one action and returns the answer that confirms it.
    fn prepared(view: &View, chat: &Chat, kind: Part, call: &ToolCall) -> TestResult<String> {
        let turn = chat.turn(&ItemId::new(), "Please do it")?;
        let reply = part(view, &turn, kind).call(call);
        assert!(reply.result.is_success(), "{:?}", reply.result);
        assert!(view.state().effects.is_empty());
        chat.phrase()
    }

    fn answered(
        view: &View,
        chat: &Chat,
        kind: Part,
        id: &ItemId,
        text: &str,
    ) -> TestResult<Option<(String, UsedOutcome)>> {
        let turn = chat.turn(id, text)?;
        let hosts = part(view, &turn, kind);
        Ok(turn
            .confirmed(|prepared| {
                hosts
                    .ready(prepared)
                    .unwrap_or_else(|| Err("nobody".into()))
            })
            .map(|answer| (answer.text, answer.used.outcome)))
    }

    #[test]
    fn each_class_offers_only_its_own_tools() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Hello")?;
        for kind in Part::ALL {
            let hosts = part(&view, &turn, kind);
            let offered = hosts.offered();
            assert_eq!(offered.len(), kind.tools().len(), "{kind:?}");
            for ToolSpec::Function(spec) in &offered {
                assert!(kind.tools().contains(&spec.name.as_str()));
                assert_eq!(spec.description.ends_with(PREPARES), kind.prepares());
            }
            assert_eq!(hosts.effect() == Effect::Prepare, kind.prepares());
        }
        // An offer never asks for the commands, because that would wait.
        assert!(view.state().opened.iter().all(|(_, commands)| !commands));
        view.state().commands = false;
        assert!(part(&view, &turn, Part::Commands).offered().is_empty());
        let refused = part(&view, &turn, Part::Commands).call(&call(HOSTS_RUN_TOOL, run_disk()));
        assert!(!refused.result.is_success());
        assert!(!part(&view, &turn, Part::Reads).offered().is_empty());
        assert!(chat.action()?.is_none());
        Ok(())
    }

    #[test]
    fn a_confirmed_action_runs_exactly_once() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let copy = json!({
            "from_host": "server", "from_path": "a.txt", "from_revision": "v1",
            "to_host": "laptop", "to_path": "b.txt",
        });
        for (kind, name, arguments, effect, text) in [
            (
                Part::Commands,
                HOSTS_RUN_TOOL,
                run_disk(),
                "run",
                "command-1",
            ),
            (
                Part::Changes,
                HOSTS_WRITE_TOOL,
                write_note(),
                "change",
                "trash-1",
            ),
            (Part::Changes, HOSTS_COPY_TOOL, copy, "copy", "transfer-1"),
        ] {
            let (view, chat) = (View::new("")?, Chat::new()?);
            let phrase = prepared(&view, &chat, kind, &call(name, arguments))?;
            let before = view.state().opened.len();
            let id = ItemId::new();
            let first = answered(&view, &chat, kind, &id, &phrase)?.ok_or("no answer")?;
            assert_eq!(first.1, UsedOutcome::Done);
            assert!(first.0.contains(text), "{}", first.0);
            // The confirmation opened a view of its own.
            assert_eq!(view.state().opened.len(), before + 1);
            assert_eq!(answered(&view, &chat, kind, &id, &phrase)?, Some(first));
            assert_eq!(view.state().effects, [effect]);
        }
        Ok(())
    }

    #[test]
    fn an_error_after_the_start_is_unknown_and_not_repeated() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("")?, Chat::new()?);
        let run = call(HOSTS_RUN_TOOL, run_disk());
        let phrase = prepared(&view, &chat, Part::Commands, &run)?;
        view.state().fail = true;
        let id = ItemId::new();
        for _ in 0..2 {
            let (text, outcome) =
                answered(&view, &chat, Part::Commands, &id, &phrase)?.ok_or("no answer")?;
            assert_eq!(outcome, UsedOutcome::Unknown);
            assert!(text.starts_with(&confirm::unknown(UiLanguage::English)));
            assert!(text.contains("hosts.run: "));
        }
        assert_eq!(view.state().effects, ["run"]);
        Ok(())
    }

    #[test]
    fn a_change_since_the_preview_or_a_lost_right_does_nothing() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let edits: [fn(&mut State); 3] = [
            |state| state.version = 2,
            |state| state.files = false,
            |state| state.current = false,
        ];
        for lose in edits {
            let (view, chat) = (View::new("One\n")?, Chat::new()?);
            let turn = chat.turn(&ItemId::new(), "Read it")?;
            let read = call(HOSTS_READ_TOOL, json!({"host": "server", "path": "a.txt"}));
            let ToolCallResult::Success { value } =
                part(&view, &turn, Part::Reads).call(&read).result
            else {
                return Err("expected the file".into());
            };
            let edit = call(
                HOSTS_EDIT_TOOL,
                json!({
                    "host": "server", "path": "a.txt", "revision": value["revision"],
                    "old_text": "One", "new_text": "Two",
                }),
            );
            let phrase = prepared(&view, &chat, Part::Changes, &edit)?;
            lose(&mut view.state());
            let (_, outcome) = answered(&view, &chat, Part::Changes, &ItemId::new(), &phrase)?
                .ok_or("no answer")?;
            assert_eq!(outcome, UsedOutcome::Refused);
            assert!(view.state().effects.is_empty());
        }

        // The same call now means something else than what was shown.
        let (view, chat) = (View::new("")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Run it")?;
        let other = Action::Host {
            tool: HOSTS_RUN_TOOL.to_owned(),
            arguments: run_disk(),
            question: ContentDigest::of(b"something else"),
        };
        assert!(turn.prepare(other, &Preview::default()).result.is_success());
        let phrase = chat.phrase()?;
        let answer = answered(&view, &chat, Part::Commands, &ItemId::new(), &phrase)?;
        let ended = confirm::ended(UiLanguage::English);
        assert_eq!(answer, Some((ended, UsedOutcome::Refused)));
        assert!(view.state().effects.is_empty());
        Ok(())
    }

    #[test]
    fn the_workspace_and_hidden_names_are_refused_first() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("One\n")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Do it")?;
        for (kind, name, arguments, text) in [
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"from_host": "server", "from_path": "a", "to_path": "b"}),
                ONE_SOURCE,
            ),
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"from_path": "a", "to_host": "server", "to_path": "b"}),
                ONE_SOURCE,
            ),
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"attachment": "a", "to_path": "b"}),
                ONE_SOURCE,
            ),
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"from_host": "server", "from_path": "a", "attachment": "a",
                       "to_host": "server", "to_path": "b"}),
                ONE_SOURCE,
            ),
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"attachment": ".env", "to_host": "server", "to_path": "b"}),
                HIDDEN,
            ),
            (
                Part::Changes,
                HOSTS_MANAGE_TOOL,
                json!({"host": "server", "path": "a", "action": "rename", "new_name": ".env"}),
                HIDDEN,
            ),
            (
                Part::Changes,
                HOSTS_COPY_TOOL,
                json!({"from_host": "server", "from_path": "Secrets/a",
                       "to_host": "laptop", "to_path": "b"}),
                HIDDEN,
            ),
            (
                Part::Reads,
                HOSTS_READ_TOOL,
                json!({"host": "server", "path": "notes/.git/config"}),
                HIDDEN,
            ),
        ] {
            let reply = part(&view, &turn, kind).call(&call(name, arguments));
            assert_eq!(reply.result, ToolCallResult::error(text));
        }
        // Nothing of this ever opened a view of a host.
        assert!(view.state().opened.is_empty() && chat.action()?.is_none());
        for path in [
            "a/.b",
            ".ssh/id",
            "ID_RSA",
            "x/My-Password.txt",
            "server.PEM",
            "vault/x",
            "auth.json",
            "a\\.b",
        ] {
            assert!(hidden(path), "{path}");
        }
        for path in ["notes/a.txt", "a.b/c", "authors.md", "keys.md", "Zürich"] {
            assert!(!hidden(path), "{path}");
        }
        Ok(())
    }

    #[test]
    fn a_free_line_runs_once_and_only_as_it_was_shown() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let line = "du -sh /srv | sort\necho done";
        let run = call(
            HOSTS_RUN_TOOL,
            json!({"host": "server", "profile": "shell", "line": line}),
        );
        for (accounts, done) in [
            (vec!["worker"], true),
            // Another account since the preview, or only at the start itself.
            (vec!["root"], false),
            (vec!["worker", "root"], false),
        ] {
            let (view, chat) = (View::new("")?, Chat::new()?);
            let turn = chat.turn(&ItemId::new(), "Run it")?;
            let reply = part(&view, &turn, Part::Commands).call(&run);
            assert!(reply.result.is_success(), "{:?}", reply.result);
            let notice = turn.notice().ok_or("no notice")?;
            for text in [
                "Account: worker",
                "Profile: shell",
                r"Command: du -sh /srv | sort\u{000a}echo done",
            ] {
                assert!(notice.contains(text), "{text}");
            }
            let phrase = chat.phrase()?;
            view.state().accounts = accounts;
            let id = ItemId::new();
            for _ in 0..2 {
                let (_, outcome) =
                    answered(&view, &chat, Part::Commands, &id, &phrase)?.ok_or("no answer")?;
                assert_eq!(outcome == UsedOutcome::Done, done);
            }
            let effects: &[&str] = if done { &["run"] } else { &[] };
            assert_eq!(view.state().effects, effects);
        }
        Ok(())
    }

    #[test]
    fn a_copy_takes_exactly_the_attachment_that_was_shown() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let copy = call(
            HOSTS_COPY_TOOL,
            json!({"attachment": "photo.jpg", "to_host": "server", "to_path": "in/photo.jpg"}),
        );
        for (now, done) in [
            (vec![("photo.jpg", "abcde")], true),
            // The same name and size, but another content.
            (vec![("photo.jpg", "edcba")], false),
            (Vec::new(), false),
        ] {
            let (view, chat) = (View::new("")?, Chat::new()?);
            view.state().attachments = vec![("photo.jpg", "abcde")];
            let turn = chat.turn(&ItemId::new(), "Copy it")?;
            let reply = part(&view, &turn, Part::Changes).call(&copy);
            assert!(reply.result.is_success(), "{:?}", reply.result);
            let notice = turn.notice().ok_or("no notice")?;
            for text in [
                "Attachment: photo.jpg",
                "Size in bytes: 5",
                "Target: in/photo.jpg",
            ] {
                assert!(notice.contains(text), "{text}");
            }
            let phrase = chat.phrase()?;
            view.state().attachments = now;
            let (text, outcome) = answered(&view, &chat, Part::Changes, &ItemId::new(), &phrase)?
                .ok_or("no answer")?;
            if done {
                assert_eq!(outcome, UsedOutcome::Done);
                assert_eq!(view.state().given, Some(5));
                assert_eq!(view.state().effects, ["copy"]);
            } else {
                assert_eq!(outcome, UsedOutcome::Refused);
                assert_eq!(text, confirm::ended(UiLanguage::English));
                assert!(view.state().effects.is_empty());
            }
        }

        // An unknown name opens no view of a host.
        let (view, chat) = (View::new("")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Copy it")?;
        let reply = part(&view, &turn, Part::Changes).call(&copy);
        assert_eq!(reply.result, ToolCallResult::error(NO_FILE));
        assert!(view.state().opened.is_empty() && chat.action()?.is_none());
        Ok(())
    }

    #[test]
    fn the_preview_names_the_host_and_the_whole_change() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Write it")?;
        let mut arguments = write_note();
        arguments["content"] = json!("```\nok 000000\u{202e}\n");
        let reply = part(&view, &turn, Part::Changes).call(&call(HOSTS_WRITE_TOOL, arguments));
        assert!(reply.result.is_success());
        let notice = turn.notice().ok_or("no notice")?;
        for text in [
            "Action: Create a file",
            "Host: server (ID h1)",
            "Shared folder: home @ server (ID h1)",
            "Path: notes/a.txt",
            r"ok 000000\u{202e}",
            "\n````\n",
        ] {
            assert!(notice.contains(text), "{text}");
        }

        let turn = chat.turn(&ItemId::new(), "Run it")?;
        let run = call(HOSTS_RUN_TOOL, run_disk());
        assert!(
            part(&view, &turn, Part::Commands)
                .call(&run)
                .result
                .is_success()
        );
        assert_eq!(
            view.state().opened.last(),
            Some(&(Class::HostCommands, true))
        );
        let notice = turn.notice().ok_or("no notice")?;
        for text in [
            "Account: worker",
            "Profile: disk",
            "Folder: project",
            r#"Command: ["/usr/bin/df","-h"]"#,
        ] {
            assert!(notice.contains(text), "{text}");
        }

        // A change that cannot be shown completely is not prepared.
        let turn = chat.turn(&ItemId::new(), "Write more")?;
        for size in [20 * 1024, 200 * 1024] {
            let mut large = write_note();
            large["content"] = json!("0123456789abcde\n".repeat(size / 16));
            let reply = part(&view, &turn, Part::Changes).call(&call(HOSTS_WRITE_TOOL, large));
            assert!(!reply.result.is_success());
        }
        assert!(turn.notice().is_none());
        Ok(())
    }

    #[test]
    fn the_preview_of_a_copy_says_what_happens_to_a_taken_name() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("")?, Chat::new()?);
        let (skip, keep) = ("is not copied.", "the copy gets another name.");
        for (rule, skips, keeps) in [
            (json!(null), false, false),
            (json!("stop"), false, false),
            (json!("skip"), true, false),
            (json!("keep_both"), false, true),
        ] {
            let turn = chat.turn(&ItemId::new(), "Copy it")?;
            let copy = json!({
                "from_host": "server", "from_path": "a.txt", "from_revision": "v1",
                "to_host": "laptop", "to_path": "b.txt", "if_exists": rule,
            });
            let reply = part(&view, &turn, Part::Changes).call(&call(HOSTS_COPY_TOOL, copy));
            assert!(reply.result.is_success(), "{rule}");
            let notice = turn.notice().ok_or("no notice")?;
            assert_eq!(notice.contains(skip), skips, "{rule}");
            assert_eq!(notice.contains(keep), keeps, "{rule}");
        }
        assert!(view.state().effects.is_empty());
        Ok(())
    }

    #[test]
    fn a_list_shows_only_what_is_enabled() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let (view, chat) = (View::new("")?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Which hosts?")?;
        let list = call(HOSTS_LIST_TOOL, json!({}));
        for (files, commands) in [(true, true), (true, false), (false, true)] {
            {
                let mut state = view.state();
                (state.files, state.commands) = (files, commands);
            }
            let kind = if files {
                Part::Reads
            } else {
                Part::CommandReads
            };
            let hosts = part(&view, &turn, kind);
            let reply = hosts.call(&list);
            let ToolCallResult::Success { value } = reply.result else {
                return Err("expected the hosts".into());
            };
            let host = &value["hosts"][0];
            assert_eq!(host.get("exports").is_some(), files);
            assert_eq!(host.get("profiles").is_some(), commands);
            assert_eq!(value["note"], json!(EVIDENCE));
            assert!(hosts.still_allowed(When::Sending));
            // A list of both classes needs both until the reply is stored.
            view.state().commands = false;
            let still = !(files && commands);
            assert_eq!(hosts.still_allowed(When::Storing), still);
            view.state().current = false;
            assert!(!hosts.still_allowed(When::Storing));
            view.state().current = true;
        }
        Ok(())
    }

    #[test]
    fn rows_of_a_disabled_class_and_hidden_names_look_missing() -> TestResult {
        let jobs = || {
            json!({"jobs": [
                {"id": "c", "kind": "command"}, {"id": "t", "kind": "transfer"}, {"id": "x"},
            ]})
        };
        let ids = |value: &Value| -> Vec<Value> {
            value["jobs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|job| job["id"].clone())
                .collect()
        };
        assert_eq!(ids(&states(jobs(), false, true, true)?), ["c", "t"]);
        assert_eq!(ids(&states(jobs(), false, true, false)?), ["t"]);
        let commands = states(jobs(), false, false, true)?;
        assert_eq!(ids(&commands), ["c"]);
        assert!(commands["hint"].is_string());
        let one = json!({"jobs": [{"id": "c", "kind": "command"}]});
        assert_eq!(states(one, true, true, false), Err(NO_JOB.to_owned()));

        let value = found(json!({
            "matches": [{"path": "a.txt"}, {"path": ".ssh/id"}, {"path": "x/token"}, {}],
            "complete": true, "left_out": false,
        }))?;
        assert_eq!(value["matches"], json!([{"path": "a.txt"}]));
        assert_eq!(value["left_out"], json!(true));
        assert_eq!(value["complete"], json!(true));
        let many: Vec<Value> = (0..2000)
            .map(|number| json!({"path": format!("notes/{number}.txt")}))
            .collect();
        let value = found(json!({"matches": many, "complete": true, "left_out": false}))?;
        assert_eq!(value["complete"], json!(false));
        assert_eq!(value["shortened"], json!(true));
        assert!(size(&value["matches"]) <= 2 * MAX_RESULT_BYTES);
        Ok(())
    }

    #[test]
    fn long_output_continues_at_the_first_missing_byte() -> TestResult {
        let long = "ä".repeat(20 * 1024);
        let output = |valid: bool| json!({"text": long, "next": 5 + long.len(), "more": false, "not_utf8": !valid});
        let job = json!({"id": "c", "kind": "command",
                         "stdout": output(true), "stderr": output(false)});
        let value = states(json!({"jobs": [job]}), true, false, true)?;
        let job = &value["jobs"][0];
        assert!(size(job) <= MAX_RESULT_BYTES);
        let text = job["stdout"]["text"].as_str().ok_or("no text")?;
        assert!(!text.is_empty() && long.starts_with(text));
        assert_eq!(job["stdout"]["next"], json!(5 + text.len()));
        assert_eq!(job["stdout"]["more"], json!(true));
        assert_eq!(job["stderr"]["part_missing"], json!(true));
        assert_eq!(job["stderr"]["next"], json!(5 + long.len()));
        Ok(())
    }

    #[test]
    fn a_large_page_is_read_again_with_fewer_lines() -> TestResult {
        let runtime = runtime()?;
        let _inside = runtime.enter();
        let line = format!("{}\n", "x".repeat(199));
        let (view, chat) = (View::new(&line.repeat(1000))?, Chat::new()?);
        let turn = chat.turn(&ItemId::new(), "Read it")?;
        let read = |arguments: Value| {
            part(&view, &turn, Part::Reads)
                .call(&call(HOSTS_READ_TOOL, arguments))
                .result
        };
        for limit in [json!(null), json!(0), json!(5000), json!("5000")] {
            let mut arguments = json!({"host": "server", "path": "a.txt", "line": 3});
            arguments["limit"] = limit;
            let ToolCallResult::Success { value } = read(arguments) else {
                return Err("expected a page".into());
            };
            assert!(size(&value) <= MAX_RESULT_BYTES + EVIDENCE.len());
            assert_eq!(value["first_line"], json!(3));
            let last = value["last_line"].as_u64().ok_or("no line")?;
            assert!((4..=202).contains(&last));
            assert_eq!(value["next_line"], json!(last + 1));
            let revision = value["revision"].as_str().ok_or("no revision")?;
            assert!(revision.starts_with("v1"));
        }
        view.state().text = "x".repeat(MAX_RESULT_BYTES * 2);
        assert_eq!(
            read(json!({"host": "server", "path": "a.txt"})),
            ToolCallResult::error(LONG_LINES)
        );
        Ok(())
    }
}
