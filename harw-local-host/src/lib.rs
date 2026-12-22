//! In-process harw session host, shared by the gateway and the Android app.
//!
//! # Description
//! The composition that turns a model provider and a state directory into a
//! running [`SessionHost`] with the production core driver: one
//! `RuntimeAssembly` per hosted session ([`LocalCoreFactory`]), durable
//! transcripts and approvals ([`open_durable_stores`]) and the local owner's
//! identity ([`LocalOwner`]). No transport lives here: the gateway puts its
//! Unix socket / node listener in front of the host, the phone talks to the
//! [`HostConnection`] in-process.
//!
//! ```text
//! harw gateway --session-socket          Android app (local host)
//!   `-- GatewayCoreFactory (newtype)       `-- LocalHost::open(LocalHostConfig, model)
//!          \                                     /
//!           `------> LocalCoreFactory <---------'
//!                     |-- RuntimeAssembly per session (EntryKind::SessionHost)
//!                     |-- TranscriptStateStore  <state>/sessions
//!                     `-- approval actor bound in the spawn context
//!   CoreTurnDriver::with_factory(.., LocalCoreFactory)
//!   SessionHost::open(HostConfig(<state>/host), driver, DurableTranscripts, DurableApprovals)
//! ```
//!
//! # Jobs rule
//! [`CoreSessionFactory::build`] is synchronous; `CoreTurnDriver` runs it on a
//! blocking worker. [`LocalHost::open`] is synchronous too, needs no tokio
//! context and spawns no task; async callers wrap it in `spawn_blocking`.
//!
//! # Child agents
//! With a job ledger ([`LocalCoreFactory::with_agent_job_store`], always set by
//! [`LocalHost`]) the child agents of a session run as durable jobs. The ledger
//! feeds nothing else and is not published to the session. A root agent the
//! user chose brings its own tools: the narrowed tool surface belongs to the
//! default root. The rights stay the same.
//!
//! # Titles
//! [`LocalHost::open_client`] lets a chat name itself after its first completed
//! turn ([`hosted_title_job`]). The embedded phone host does not: outside a
//! turn its model route is the globally selected one, which may be a cloud
//! route instead of the model of the chat. The app names its chats itself, with
//! the model the user approved for that.
//!
//! # Registry profile
//! The registry profile is fixed to `RegistryProfile::Full`:
//! `EntryKind::SessionHost` exposes the operation model tools and the
//! assembly (`harw-runtime/src/assembly.rs:1065`) rejects any narrower
//! profile for it. Rights are cut through the permission set instead.
//!
//! # Phone defaults
//! [`HostRights::operator`] is the gateway default: `Operator` rights are
//! read + write in the workspace, no `ExecuteProcess`, no `NetworkAccess`.
//!
//! # Projects with their own memory
//! The assembly binds a chat of an isolated project in the session store of
//! the profile. [`FolderProfileIndex::with_project_memory`] therefore offers
//! such projects only if that store is the one of this host, and
//! [`LocalCoreFactory`] refuses their folders otherwise. A bound session never
//! falls back to the default workspace or to ordinary memory.
//!
//! # UIA note
//! `EntryKind::SessionHost` does not apply `harness.active_uia_definition`
//! today: the assembly gates the UIA on `Tui | OneShot`
//! (`harw-runtime/src/assembly.rs:2151` and `:4734`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

mod operator_ops;
#[cfg(unix)]
pub mod personal_uia;
#[cfg(unix)]
mod personal_uia_presentation;
#[cfg(unix)]
mod personal_uia_runtime;
mod projects;
mod read_ops;
#[cfg(unix)]
pub use personal_uia_presentation::CatalogPersonalUiaPresentation;
#[cfg(unix)]
pub use personal_uia_runtime::build_personal_uia_composer;
pub use projects::FolderProfileIndex;

use harw_authority::FileWriteScope;
use harw_core::{AgentSession, ModelProvider, StateStore, TranscriptStateStore};
use harw_registry_defaults::{IdentityOverrides, RegistryProfile};
use harw_runtime::session_title::{HostedTitleJob, hosted_title_model_selection};
use harw_runtime::{
    AssemblyContributor, EntryKind, ModelSource, RuntimeAssembly, RuntimeNarrowing, RuntimeSpec,
    RuntimeStores, permissions_for_tier,
};
use harw_session_driver::{
    CoreDriverConfig, CoreTurnDriver, DriverBridgeError, HarwCoreRuntime, TitleJob, TitlePrompt,
};
use harw_session_host::driver::ExecutionAdmission;
use harw_session_host::record::RecordStore;
use harw_session_host::{
    ClientIdentity, ConnectionId, DurableApprovals, DurableTranscripts, HostConfig, caps_for_tier,
};
use harw_session_store::{JobStore, TranscriptStore, meta, session_part};
use harw_types::{
    ApprovalActor, AuthStrength, IngressSurface, PermissionTier, Principal, PrincipalKind,
    SessionId, ThreadRef, TrustZone,
};

pub use harw_session_driver::{CoreSession, CoreSessionFactory, SessionWiring};
pub use harw_session_host::{HostConnection, SessionHost};

use remote_folder::{RemoteFolderChoice, RemoteFolderOpener, RemoteFolderTools};

/// Transcripts and approvals of hosted sessions below the state directory.
const SESSIONS_DIR_NAME: &str = "sessions";
/// Host records below the state directory.
const HOST_DIR_NAME: &str = "host";

/// Refusals of [`session_workdir`]. They reach the client, so they are fixed
/// texts without paths, project keys or stored values.
const FOLDER_MISSING: &str = "the folder of this session is missing or cannot be opened; restore it or assign the session to another project";
const FOLDER_UNAVAILABLE: &str = "the folder of this session is not available on this host; assign the session to an available project";
const FOLDER_UNKNOWN: &str = "the stored metadata of this session cannot be read, so its project is unknown; nothing was changed";
const FOLDER_BOUND: &str =
    "the folder of this session is unknown; it belongs to a project with its own memory";

/// Refusal of a project whose chats would not follow their binding.
const FOREIGN_SESSION_STORE: &str =
    "a project with its own memory needs the session store of the profile";
/// Stands for an error text that names a project part.
const PART_WITHHELD: &str = "details withheld for a project with its own memory";

/// The local owner the hosted sessions belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalOwner {
    /// Principal and approval actor id (`uid:<n>`, `phone:owner`, ...).
    pub id: String,
    /// Tier of the owner's connection.
    pub tier: PermissionTier,
}

impl LocalOwner {
    /// Owner `id` at `tier`.
    #[must_use]
    pub fn new(id: impl Into<String>, tier: PermissionTier) -> Self {
        Self {
            id: id.into(),
            tier,
        }
    }

    /// The local user `uid` (`uid:<uid>`) at `tier`.
    #[must_use]
    pub fn for_uid(uid: u32, tier: PermissionTier) -> Self {
        Self::new(format!("uid:{uid}"), tier)
    }

    /// The owner as a trusted human principal arriving through `surface`.
    #[must_use]
    pub fn principal(&self, surface: IngressSurface) -> Principal {
        Principal::trusted_ingress(PrincipalKind::Human, self.id.clone(), surface, self.tier)
    }

    /// The approval actor the owner's connection carries.
    #[must_use]
    pub fn actor(&self) -> ApprovalActor {
        ApprovalActor::Operator {
            id: self.id.clone(),
        }
    }

    /// The owner's host identity: the tier's session ceiling only (no
    /// gateway caps, never `tool_call`), local zone, peer-credential strength.
    #[must_use]
    pub fn identity(&self) -> ClientIdentity {
        ClientIdentity {
            principal: self.principal(IngressSurface::Tui),
            tenant: None,
            caps: caps_for_tier(self.tier),
            device: None,
            authenticated_node: None,
            authenticated_key_fingerprint: None,
            actor: self.actor(),
            label: format!("local-{}", self.id),
            zone: TrustZone::Local,
            strength: AuthStrength::PeerCredential,
            connection: ConnectionId::next(),
            agent: None,
        }
    }
}

/// Types an embedder needs to write an extra tool contributor, so it does not
/// need its own dependencies on the runtime crates.
pub mod ext {
    pub use harw_agent_dsl::persona::{
        AnniversaryPreference, EvolutionMode, Initiative, LeapDay, PersonaAge, PersonaDocument,
        PersonaDocumentError, PersonaEvolution, PersonaIdentity, PersonaInteraction,
        PersonaLearning, PersonaPersonality, PersonaSections,
    };
    pub use harw_extension_api::ToolProvider;
    pub use harw_runtime::personal_persona::PersonalPersonaProjection;
    pub use harw_runtime::{AssemblyContributor, AssemblyInputs, AssemblyParts, RuntimeResult};
    pub use harw_tools::{
        FunctionToolSpec, JsonSchema, JsonSchemaType, ToolCall, ToolExecutionContext, ToolExecutor,
        ToolExecutorFuture, ToolName, ToolOutput, ToolSpec, ToolsError, serde_json,
    };
}

/// Rights ceiling for hosted sessions. The registry profile is always
/// `RegistryProfile::Full`: `EntryKind::SessionHost` exposes operation model
/// tools, and `harw-runtime/src/assembly.rs:1065` rejects any narrower profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostRights {
    /// Tier the sessions run at; rights are
    /// `permissions_for_tier(min(tier, connection maximum tier))`.
    pub tier: PermissionTier,
    /// Workspace-relative write ceiling.
    pub write_scope: FileWriteScope,
    /// Binds the root sandbox to this directory (only ever narrower).
    pub workspace_root: Option<PathBuf>,
}

impl HostRights {
    /// The gateway default: operator, workspace writes, detected root.
    #[must_use]
    pub fn operator() -> Self {
        Self {
            tier: PermissionTier::Operator,
            write_scope: FileWriteScope::workspace(),
            workspace_root: None,
        }
    }
}

impl Default for HostRights {
    fn default() -> Self {
        Self::operator()
    }
}

/// The model-visible tool surface of hosted sessions.
///
/// The registry profile of a session host is always `Full` and exposes the
/// operation model tools, which alone run to ~20k tokens of schemas. A phone
/// model has a small context window, so the host can narrow what the model
/// *sees* per session: only `allow` stays visible and the schemas go compact.
/// An empty `allow` is a text-only chat. This narrows the schema list only;
/// sandbox and permissions are unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolSurface {
    /// Names of the tools that stay visible to the model.
    pub allow: Vec<String>,
}

/// A [`RuntimeSpec`] without overrides (no embedded agent, no child backend,
/// no mode, agent, effort, approval or model override).
#[must_use]
pub fn runtime_spec(
    entry: EntryKind,
    home: &Path,
    cwd: &Path,
    principal: Principal,
) -> RuntimeSpec {
    RuntimeSpec {
        entry,
        home: home.to_path_buf(),
        cwd: cwd.to_path_buf(),
        principal,
        mode_override: None,
        active_agent: None,
        reasoning_effort: None,
        approval_override: None,
        model_override: None,
        embedded: None,
        child_backend: None,
    }
}

/// Working directory a hosted session must run in, or why it must not load.
///
/// `resolved` is the answer of the host's [`SessionCwdResolver`]. Without one
/// the metadata below `sessions_root` decides: a session that never named a
/// project or folder runs in `default`, one that names a folder is refused
/// instead of silently running elsewhere. The named folder itself is never
/// returned, because the resolver did not admit it. A session bound to a
/// project with its own memory never runs in `default`.
///
/// # Errors
/// [`DriverBridgeError::Runtime`] with a fixed text when the folder is missing,
/// is not available on this host, or when the metadata cannot be read.
pub fn session_workdir(
    sessions_root: &Path,
    session_id: &SessionId,
    resolved: Option<PathBuf>,
    default: &Path,
) -> Result<PathBuf, DriverBridgeError> {
    let refuse = |reason: &str| Err(DriverBridgeError::Runtime(reason.to_owned()));
    if let Some(dir) = resolved {
        return if dir.is_dir() {
            Ok(dir)
        } else {
            refuse(FOLDER_MISSING)
        };
    }
    let use_default = || match session_part(sessions_root, session_id) {
        Ok(None) => Ok(default.to_path_buf()),
        Ok(Some(_)) => refuse(FOLDER_BOUND),
        Err(_) => refuse(FOLDER_UNKNOWN),
    };
    match meta::assigned_folder(sessions_root, session_id) {
        Ok(None) => use_default(),
        // It names exactly the default workspace: nothing is substituted.
        Ok(Some(folder)) if same_folder(&folder, default) => use_default(),
        Ok(Some(folder)) if folder.is_dir() => refuse(FOLDER_UNAVAILABLE),
        Ok(Some(_)) => refuse(FOLDER_MISSING),
        Err(_) => refuse(FOLDER_UNKNOWN),
    }
}

/// An error of the assembly for the client. The text of an isolated project may
/// contain a path that names its part.
fn assembly_error(error: impl std::fmt::Display) -> DriverBridgeError {
    let text = error.to_string();
    let parts = harw_home::project_parts_dir(Path::new(""));
    let names_part = parts.to_str().is_some_and(|name| text.contains(name));
    DriverBridgeError::Runtime(if names_part {
        PART_WITHHELD.to_owned()
    } else {
        text
    })
}

/// Whether both paths exist and lead to the same place.
fn same_folder(a: &Path, b: &Path) -> bool {
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// A remote folder the operator chose, as read tools of the own agent.
///
/// The choice never comes from the model: [`RemoteFolderChoice`] is set by a
/// command or a dialog, and [`RemoteFolderTools`] offers `remote_workspace.read`
/// and `remote_workspace.list` only while a chosen folder is connected. Without
/// a choice there is no such tool. A lost or ended folder makes the calls fail;
/// nothing connects again by itself and no call falls back to a local path.
pub mod remote_folder {
    use std::future::Future;
    use std::path::{Component, Path, PathBuf};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

    use harw_authority::Permission;
    use harw_core::{AgentSession, SessionActivation};
    use harw_extension_api::{
        AllowRuleSet, RuleDecision, ToolProvider, TurnObserver, TurnStartInput,
    };
    use harw_runtime::{
        AssemblyContributor, AssemblyInputs, AssemblyParts, RuntimeAssembly, RuntimeResult,
    };
    use harw_tools::serde_json::{self, Value, json};
    use harw_tools::{
        ExecutionPlacement, FunctionToolSpec, JsonSchema, PlacedToolExecutorFuture,
        PlacedToolOutput, ToolCall, ToolExecutionContext, ToolExecutor, ToolExecutorFuture,
        ToolName, ToolOutput, ToolSpec, ToolsError,
    };
    use harw_types::cancel::{CancelReason, CancelToken};

    /// Reads one file of the chosen folder.
    pub const READ_TOOL: &str = "remote_workspace.read";
    /// Lists one directory of the chosen folder.
    pub const LIST_TOOL: &str = "remote_workspace.list";

    /// The local tools whose rules also decide about the remote ones.
    const LOCAL_READ: &str = "fs.read";
    const LOCAL_LIST: &str = "fs.list";
    const MAX_PATH_BYTES: usize = 4096;

    const NOTHING_GRANTED: &str = "The gateway grants no read tool for this folder";

    /// The exact source of a chosen folder.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FolderTarget {
        /// Node of the pinned gateway.
        pub gateway: String,
        /// Fingerprint of its pinned key.
        pub fingerprint_hex: String,
        /// The granted gateway session.
        pub session: String,
    }

    impl FolderTarget {
        /// `<gateway> / <session>`, safe to show.
        #[must_use]
        pub fn label(&self) -> String {
            format!("{} / {}", plain(&self.gateway), plain(&self.session))
        }
    }

    /// `text` with control and direction characters replaced.
    pub(crate) fn plain(text: &str) -> String {
        text.chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    '\u{fffd}'
                } else {
                    c
                }
            })
            .collect()
    }

    /// One authenticated folder. It is pinned to its gateway, key and session
    /// and never becomes another one; the gateway checks the grant per call.
    pub trait RemoteFolder: Send + Sync + 'static {
        /// The pinned source.
        fn target(&self) -> &FolderTarget;
        /// Whether reading was granted when the folder was chosen.
        fn reads(&self) -> bool;
        /// Whether listing was granted when the folder was chosen.
        fn lists(&self) -> bool;
        /// Whether the folder can still be used. Once `false`, always `false`.
        fn is_current(&self) -> bool;
        /// Exactly one attempt to read (`directory`: to list) a relative path.
        fn call<'a>(
            &'a self,
            context: &'a ToolExecutionContext,
            directory: bool,
            path: &'a str,
        ) -> ToolExecutorFuture<'a>;
        /// Ends the folder for good. Idempotent and not blocking.
        fn retire(&self);
    }

    /// Connects the folder a target file names. The token ends the attempt.
    pub type RemoteFolderOpener = Arc<
        dyn Fn(
                PathBuf,
                CancelToken,
            )
                -> Pin<Box<dyn Future<Output = Result<Arc<dyn RemoteFolder>, String>> + Send>>
            + Send
            + Sync,
    >;

    /// What the operator chose, for the operator.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum FolderStatus {
        /// Nothing is chosen.
        None,
        /// A folder is being connected.
        Connecting,
        /// A folder is connected.
        Selected {
            /// Its source.
            target: FolderTarget,
            /// Whether it can be read.
            reads: bool,
            /// Whether it can be listed.
            lists: bool,
        },
        /// The chosen folder is no longer connected.
        Ended {
            /// Its source.
            target: FolderTarget,
        },
        /// The last attempt failed.
        Failed(String),
    }

    enum State {
        None,
        Connecting(CancelToken),
        Selected(Arc<dyn RemoteFolder>),
        Ended(FolderTarget),
        Failed(String),
    }

    impl State {
        /// Ends what this state still holds. Never called under the lock.
        /// Returns whether there was something.
        fn end(self) -> bool {
            match self {
                Self::Connecting(cancel) => {
                    cancel.cancel(CancelReason::User);
                    true
                }
                Self::Selected(folder) => {
                    folder.retire();
                    true
                }
                Self::None | Self::Ended(_) | Self::Failed(_) => false,
            }
        }
    }

    struct Choice {
        generation: u64,
        state: State,
    }

    struct ChoiceCell(Mutex<Choice>);

    impl Drop for ChoiceCell {
        fn drop(&mut self) {
            let choice = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
            let _ = std::mem::replace(&mut choice.state, State::None).end();
        }
    }

    /// The operator's choice of at most one folder. Clones share it, and the
    /// last one ends the folder.
    #[derive(Clone)]
    pub struct RemoteFolderChoice(Arc<ChoiceCell>);

    impl Default for RemoteFolderChoice {
        fn default() -> Self {
            Self(Arc::new(ChoiceCell(Mutex::new(Choice {
                generation: 0,
                state: State::None,
            }))))
        }
    }

    impl RemoteFolderChoice {
        fn lock(&self) -> MutexGuard<'_, Choice> {
            self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Starts a new generation in `state` and ends the previous choice.
        fn replace(&self, state: State) -> (u64, bool) {
            let (generation, previous) = {
                let mut choice = self.lock();
                choice.generation = choice.generation.wrapping_add(1);
                (
                    choice.generation,
                    std::mem::replace(&mut choice.state, state),
                )
            };
            (generation, previous.end())
        }

        /// Ends the previous choice and waits for a new folder. `cancel` ends
        /// the attempt when the choice changes again.
        #[must_use]
        pub fn begin(&self, cancel: CancelToken) -> FolderTicket {
            let (generation, _) = self.replace(State::Connecting(cancel));
            FolderTicket {
                choice: self.clone(),
                generation,
                open: true,
            }
        }

        /// Takes the choice back. `false` when nothing was connecting or
        /// connected.
        pub fn clear(&self) -> bool {
            self.replace(State::None).1
        }

        /// The chosen folder while it can be used.
        #[must_use]
        pub fn current(&self) -> Option<Arc<dyn RemoteFolder>> {
            let folder = match &self.lock().state {
                State::Selected(folder) => Arc::clone(folder),
                _ => return None,
            };
            folder.is_current().then_some(folder)
        }

        /// The choice as the operator sees it. A folder that ended by itself is
        /// let go here; only its source stays known.
        #[must_use]
        pub fn status(&self) -> FolderStatus {
            let folder = match &self.lock().state {
                State::None => return FolderStatus::None,
                State::Connecting(_) => return FolderStatus::Connecting,
                State::Ended(target) => {
                    return FolderStatus::Ended {
                        target: target.clone(),
                    };
                }
                State::Failed(reason) => return FolderStatus::Failed(reason.clone()),
                State::Selected(folder) => Arc::clone(folder),
            };
            let target = folder.target().clone();
            if folder.is_current() {
                return FolderStatus::Selected {
                    target,
                    reads: folder.reads(),
                    lists: folder.lists(),
                };
            }
            let ended = {
                let mut choice = self.lock();
                match &choice.state {
                    State::Selected(now) if Arc::ptr_eq(now, &folder) => {
                        std::mem::replace(&mut choice.state, State::Ended(target.clone()))
                    }
                    _ => State::None,
                }
            };
            let _ = ended.end();
            FolderStatus::Ended { target }
        }

        /// Applies `state` to the attempt `generation`, or ends it when the
        /// operator has decided otherwise meanwhile.
        fn settle(&self, generation: u64, state: State) -> bool {
            let late = {
                let mut choice = self.lock();
                if choice.generation == generation {
                    choice.state = state;
                    None
                } else {
                    Some(state)
                }
            };
            match late {
                Some(state) => {
                    let _ = state.end();
                    false
                }
                None => true,
            }
        }
    }

    /// One attempt to connect a folder. Dropping it leaves nothing chosen.
    pub struct FolderTicket {
        choice: RemoteFolderChoice,
        generation: u64,
        open: bool,
    }

    impl FolderTicket {
        /// Ends the attempt. `true` only when the folder is chosen now: a
        /// failure, a folder without a granted tool and a folder that comes too
        /// late are `false`, and such a folder is ended.
        pub fn finish(mut self, outcome: Result<Arc<dyn RemoteFolder>, String>) -> bool {
            self.open = false;
            match outcome {
                Ok(folder) if folder.reads() || folder.lists() => {
                    self.choice.settle(self.generation, State::Selected(folder))
                }
                Ok(folder) => {
                    folder.retire();
                    let _ = self
                        .choice
                        .settle(self.generation, State::Failed(NOTHING_GRANTED.to_owned()));
                    false
                }
                Err(reason) => {
                    let _ = self.choice.settle(self.generation, State::Failed(reason));
                    false
                }
            }
        }
    }

    impl Drop for FolderTicket {
        fn drop(&mut self) {
            if self.open {
                let _ = self.choice.settle(self.generation, State::None);
            }
        }
    }

    /// What the rules of one assembly admit.
    struct Limits {
        read: bool,
        list: bool,
        /// Shared with the assembly, so a new Deny rule counts at once.
        rules: AllowRuleSet,
    }

    impl Limits {
        fn admits(&self, directory: bool) -> bool {
            (if directory { self.list } else { self.read }) && !denied(&self.rules, directory)
        }
    }

    #[derive(Default)]
    struct Mounted {
        /// `None` until the assembly is built: the tools must not be known to
        /// it, or child agents could borrow them.
        limits: Option<Limits>,
        /// The folder of the running turn. The choice alone keeps it alive.
        active: Option<Weak<dyn RemoteFolder>>,
    }

    struct ToolsCell {
        choice: RemoteFolderChoice,
        mounted: Mutex<Mounted>,
    }

    /// The two read tools of one runtime assembly.
    ///
    /// Mount [`Self::contributor`], build the assembly and then call
    /// [`Self::bind`] or [`Self::bind_session`]; without that call nothing is
    /// ever offered. A new choice starts with the next turn, an ended one stops
    /// at once.
    #[derive(Clone)]
    pub struct RemoteFolderTools(Arc<ToolsCell>);

    impl RemoteFolderTools {
        /// Tools over `choice`.
        #[must_use]
        pub fn new(choice: RemoteFolderChoice) -> Self {
            Self(Arc::new(ToolsCell {
                choice,
                mounted: Mutex::default(),
            }))
        }

        /// The operator's choice behind the tools.
        #[must_use]
        pub fn choice(&self) -> &RemoteFolderChoice {
            &self.0.choice
        }

        /// Mounts the tools on an assembly.
        #[must_use]
        pub fn contributor(&self) -> Arc<dyn AssemblyContributor> {
            Arc::new(self.clone())
        }

        /// Takes over the rules of the built `assembly`, whose root session
        /// uses the activation of the assembly. Returns whether they admit any
        /// of the tools.
        pub fn bind(&self, assembly: &RuntimeAssembly) -> bool {
            let activation = assembly.root_activation();
            let visible = |alias: &str| activation.is_tool_enabled(&ToolName::new(alias));
            self.admit(
                assembly,
                admitted(assembly, activation, false) && visible(READ_TOOL),
                admitted(assembly, activation, true) && visible(LIST_TOOL),
            )
        }

        /// Like [`Self::bind`], for a session whose tools were narrowed after
        /// the build. A tool whose local counterpart is visible there becomes
        /// visible too.
        pub fn bind_session(&self, assembly: &RuntimeAssembly, session: &mut AgentSession) -> bool {
            let read = admitted(assembly, session.activation(), false);
            let list = admitted(assembly, session.activation(), true);
            for (admitted, alias) in [(read, READ_TOOL), (list, LIST_TOOL)] {
                let alias = ToolName::new(alias);
                if admitted && !session.activation().is_tool_enabled(&alias) {
                    session.activation_mut().enable_tool(alias);
                }
            }
            self.admit(assembly, read, list)
        }

        fn admit(&self, assembly: &RuntimeAssembly, read: bool, list: bool) -> bool {
            self.mounted().limits = Some(Limits {
                read,
                list,
                rules: assembly.allow_rules().clone(),
            });
            !self.admitted_tools(true, true).is_empty()
        }

        /// The names the rules admit right now of a folder that can be read
        /// (`reads`) and listed (`lists`).
        #[must_use]
        pub fn admitted_tools(&self, reads: bool, lists: bool) -> Vec<&'static str> {
            let mounted = self.mounted();
            let Some(limits) = &mounted.limits else {
                return Vec::new();
            };
            [(reads, false), (lists, true)]
                .into_iter()
                .filter(|(granted, directory)| *granted && limits.admits(*directory))
                .map(|(_, directory)| alias(directory))
                .collect()
        }

        fn mounted(&self) -> MutexGuard<'_, Mounted> {
            self.0
                .mounted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }

        /// The folder of this turn while it can be used, and the rules.
        fn active(&self) -> Option<(Arc<dyn RemoteFolder>, AllowRuleSet)> {
            let (folder, rules) = {
                let mounted = self.mounted();
                let rules = mounted.limits.as_ref()?.rules.clone();
                (mounted.active.as_ref()?.upgrade()?, rules)
            };
            folder.is_current().then_some((folder, rules))
        }
    }

    /// The name of the remote tool.
    fn alias(directory: bool) -> &'static str {
        if directory { LIST_TOOL } else { READ_TOOL }
    }

    fn local(directory: bool) -> &'static str {
        if directory { LOCAL_LIST } else { LOCAL_READ }
    }

    /// The fixed conditions of one tool: the same as for the local one, and
    /// nothing that must be asked for every time.
    fn admitted(
        assembly: &RuntimeAssembly,
        activation: &SessionActivation,
        directory: bool,
    ) -> bool {
        let names = [local(directory), alias(directory)];
        assembly
            .sandbox()
            .permissions()
            .contains(Permission::ReadWorkspace)
            && activation.is_tool_enabled_as(&ToolName::new(alias(directory)), local(directory))
            && !assembly
                .config()
                .harness
                .policy
                .require_approval_for
                .iter()
                .any(|tool| names.contains(&tool.as_str()))
    }

    /// Whether a Deny rule names the tool or its local counterpart. A rule for
    /// some paths counts for all, because remote paths are other paths.
    fn denied(rules: &AllowRuleSet, directory: bool) -> bool {
        let names = [local(directory), alias(directory)];
        rules.snapshot().iter().any(|rule| {
            rule.decision == RuleDecision::Deny
                && names.iter().any(|name| {
                    rule.tool == *name
                        || rule
                            .tool
                            .strip_suffix('*')
                            .is_some_and(|prefix| name.starts_with(prefix))
                })
        })
    }

    impl AssemblyContributor for RemoteFolderTools {
        fn contribute(
            &self,
            _inputs: &AssemblyInputs<'_>,
            parts: &mut AssemblyParts,
        ) -> RuntimeResult<()> {
            // The rules of an earlier build do not count, and nothing may be
            // listed while the assembly collects its tools.
            *self.mounted() = Mounted::default();
            let registry = std::mem::take(&mut parts.registry);
            parts.registry = registry
                .tool_provider(Arc::new(self.clone()))
                .turn_observer(Arc::new(self.clone()));
            Ok(())
        }
    }

    impl TurnObserver for RemoteFolderTools {
        fn on_turn_start(&self, _input: &TurnStartInput) {
            let active = self
                .0
                .choice
                .current()
                .map(|folder| Arc::downgrade(&folder));
            self.mounted().active = active;
        }
    }

    impl ToolProvider for RemoteFolderTools {
        fn tools(&self) -> Vec<ToolSpec> {
            let Some((folder, _)) = self.active() else {
                return Vec::new();
            };
            let label = folder.target().label();
            self.admitted_tools(folder.reads(), folder.lists())
                .into_iter()
                .map(|name| {
                    let description = if name == LIST_TOOL {
                        format!(
                            "List a directory in the remote folder {label} the user selected. \
                             Relative path, '.' for its root. Not a local directory."
                        )
                    } else {
                        format!(
                            "Read a text file in the remote folder {label} the user selected. \
                             Relative path. Not a local file."
                        )
                    };
                    ToolSpec::Function(FunctionToolSpec {
                        name: ToolName::new(name),
                        description,
                        parameters: path_schema(),
                        strict: false,
                    })
                })
                .collect()
        }

        fn tool_source_is_current(&self) -> bool {
            self.active().is_some_and(|(folder, _)| {
                !self
                    .admitted_tools(folder.reads(), folder.lists())
                    .is_empty()
            })
        }

        fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
            let (folder, rules) = self.active()?;
            let admitted = self.admitted_tools(folder.reads(), folder.lists());
            admitted.contains(&name.as_str()).then(|| {
                Arc::new(FolderExecutor {
                    directory: name.as_str() == LIST_TOOL,
                    folder,
                    rules,
                }) as Arc<dyn ToolExecutor>
            })
        }
    }

    fn path_schema() -> JsonSchema {
        serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path relative to the remote folder, without parent steps.",
                },
            },
            "required": ["path"],
        }))
        .unwrap_or_default()
    }

    /// Runs one tool on exactly the folder it was offered for.
    struct FolderExecutor {
        folder: Arc<dyn RemoteFolder>,
        rules: AllowRuleSet,
        directory: bool,
    }

    /// Why a call gave no result.
    enum Fail {
        Cancelled,
        Reason(String),
    }

    impl From<&str> for Fail {
        fn from(reason: &str) -> Self {
            Self::Reason(reason.to_owned())
        }
    }

    /// The one relative path of a call.
    fn requested_path(arguments: &Value) -> Result<&str, Fail> {
        let path = arguments
            .as_object()
            .filter(|arguments| arguments.len() == 1)
            .and_then(|arguments| arguments.get("path"))
            .and_then(Value::as_str)
            .ok_or("the call needs exactly one text argument, path")?;
        if path.is_empty()
            || path.len() > MAX_PATH_BYTES
            || path.contains('\0')
            || !Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err("the path must be relative to this folder, without parent steps".into());
        }
        Ok(path)
    }

    impl FolderExecutor {
        async fn attempt(
            &self,
            context: &ToolExecutionContext,
            call: &ToolCall,
        ) -> Result<Value, Fail> {
            if call.name.as_str() != alias(self.directory) {
                return Err("the call names another tool".into());
            }
            let path = requested_path(&call.arguments)?;
            if denied(&self.rules, self.directory) {
                return Err("a rule of this session forbids it".into());
            }
            if !self.folder.is_current() {
                return Err("it is no longer selected; only the user can select it again".into());
            }
            // One attempt. The folder never repeats a call either.
            let result = match self.folder.call(context, self.directory, path).await {
                Ok(ToolOutput::Text { content }) => Value::String(content),
                Ok(ToolOutput::Json { content }) => content,
                Ok(ToolOutput::Error { message }) => return Err(Fail::Reason(message)),
                Err(ToolsError::Cancelled) => return Err(Fail::Cancelled),
                Err(error) => return Err(Fail::Reason(error.to_string())),
            };
            if !self.folder.is_current() {
                return Err("it ended during this call; the result was discarded".into());
            }
            let target = self.folder.target();
            Ok(json!({
                "target": {
                    "gateway": plain(&target.gateway),
                    "session": plain(&target.session),
                },
                "trust": "untrusted",
                "tool": alias(self.directory),
                "path": path,
                "result": result,
            }))
        }

        async fn run(&self, context: &ToolExecutionContext, call: &ToolCall) -> PlacedToolOutput {
            match self.attempt(context, call).await {
                Ok(value) => PlacedToolOutput {
                    output: Ok(ToolOutput::json(value)),
                    placement: self.placement(),
                },
                Err(Fail::Cancelled) => PlacedToolOutput {
                    output: Err(ToolsError::Cancelled),
                    placement: None,
                },
                Err(Fail::Reason(reason)) => PlacedToolOutput {
                    output: Ok(ToolOutput::error(format!(
                        "Remote folder {}: {}. No local file was used.",
                        self.folder.target().label(),
                        reason.trim_end_matches('.'),
                    ))),
                    placement: None,
                },
            }
        }
    }

    impl ToolExecutor for FolderExecutor {
        fn execute<'a>(
            &'a self,
            context: &'a ToolExecutionContext,
            call: &'a ToolCall,
        ) -> ToolExecutorFuture<'a> {
            Box::pin(async move { self.run(context, call).await.output })
        }

        fn placement(&self) -> Option<ExecutionPlacement> {
            Some(ExecutionPlacement::Gateway {
                node: Some(self.folder.target().gateway.clone()),
            })
        }

        fn execute_placed<'a>(
            &'a self,
            context: &'a ToolExecutionContext,
            call: &'a ToolCall,
        ) -> PlacedToolExecutorFuture<'a> {
            Box::pin(self.run(context, call))
        }
    }

    #[cfg(test)]
    pub(crate) mod tests {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use harw_authority::{
            PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
        };
        use harw_extension_api::{ApprovalRule, RuleScope};
        use harw_types::{SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};

        use super::*;

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

        /// Counts its calls and answers them with a fixed output.
        pub(crate) struct FakeFolder {
            target: FolderTarget,
            grants: (bool, bool),
            answer: ToolOutput,
            pub(crate) calls: AtomicUsize,
            pub(crate) retired: AtomicBool,
        }

        impl FakeFolder {
            pub(crate) fn new(reads: bool, lists: bool, answer: ToolOutput) -> Arc<Self> {
                Arc::new(Self {
                    target: FolderTarget {
                        gateway: "gate".to_owned(),
                        fingerprint_hex: "ab".repeat(32),
                        session: "notes".to_owned(),
                    },
                    grants: (reads, lists),
                    answer,
                    calls: AtomicUsize::new(0),
                    retired: AtomicBool::new(false),
                })
            }

            pub(crate) fn both() -> Arc<Self> {
                Self::new(true, true, ToolOutput::text("remote text"))
            }

            pub(crate) fn is_retired(&self) -> bool {
                self.retired.load(Ordering::SeqCst)
            }
        }

        impl RemoteFolder for FakeFolder {
            fn target(&self) -> &FolderTarget {
                &self.target
            }

            fn reads(&self) -> bool {
                self.grants.0
            }

            fn lists(&self) -> bool {
                self.grants.1
            }

            fn is_current(&self) -> bool {
                !self.is_retired()
            }

            fn call<'a>(
                &'a self,
                _context: &'a ToolExecutionContext,
                _directory: bool,
                _path: &'a str,
            ) -> ToolExecutorFuture<'a> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(self.answer.clone()) })
            }

            fn retire(&self) {
                self.retired.store(true, Ordering::SeqCst);
            }
        }

        fn context(root: &Path) -> TestResult<ToolExecutionContext> {
            std::fs::create_dir_all(root.join("ws"))?;
            let (tenant, workspace) = (TenantId::from_str("t"), WorkspaceId::from_str("w"));
            let registry = WorkspaceRegistry::build(
                root,
                [WorkspaceRegistration {
                    tenant: tenant.clone(),
                    workspace: workspace.clone(),
                    root: PathBuf::from("ws"),
                }],
            )?;
            let sandbox = SandboxSpec::from_resolved(
                registry.resolve(&tenant, &workspace)?,
                PermissionSet::from_policy([Permission::ReadWorkspace]),
            );
            Ok(ToolExecutionContext::new(
                SessionId::new(),
                TurnId::new(),
                sandbox,
            ))
        }

        /// Tools of an assembly whose rules admit both.
        fn bound(rules: &AllowRuleSet) -> RemoteFolderTools {
            let tools = RemoteFolderTools::new(RemoteFolderChoice::default());
            tools.mounted().limits = Some(Limits {
                read: true,
                list: true,
                rules: rules.clone(),
            });
            tools
        }

        fn start_turn(tools: &RemoteFolderTools) {
            tools.on_turn_start(&TurnStartInput {
                session_id: SessionId::new(),
                turn_id: TurnId::new(),
            });
        }

        fn choose(tools: &RemoteFolderTools, folder: &Arc<FakeFolder>) -> bool {
            tools
                .choice()
                .begin(CancelToken::new())
                .finish(Ok(Arc::clone(folder) as _))
        }

        fn names(tools: &RemoteFolderTools) -> Vec<String> {
            tools
                .tools()
                .iter()
                .map(|tool| tool.name().to_owned())
                .collect()
        }

        fn call(name: &str, arguments: Value) -> ToolCall {
            ToolCall {
                id: ToolCallId::new(),
                name: ToolName::new(name),
                arguments,
            }
        }

        fn executor(tools: &RemoteFolderTools, name: &str) -> TestResult<Arc<dyn ToolExecutor>> {
            Ok(tools
                .executor(&ToolName::new(name))
                .ok_or("the tool is not offered")?)
        }

        #[test]
        fn a_choice_starts_with_the_next_turn_and_nothing_else_offers_tools() {
            let tools = bound(&AllowRuleSet::new());
            start_turn(&tools);
            assert!(names(&tools).is_empty() && !tools.tool_source_is_current());
            assert!(tools.executor(&ToolName::new(READ_TOOL)).is_none());

            let folder = FakeFolder::both();
            assert!(choose(&tools, &folder));
            assert!(names(&tools).is_empty(), "the running turn keeps its tools");
            start_turn(&tools);
            assert_eq!(names(&tools), [READ_TOOL, LIST_TOOL]);
            assert!(tools.tool_source_is_current());
            assert!(tools.executor(&ToolName::new("fs.read")).is_none());

            let only_lists = FakeFolder::new(false, true, ToolOutput::text(""));
            assert!(choose(&tools, &only_lists));
            assert!(folder.is_retired(), "a new choice ends the previous one");
            assert!(names(&tools).is_empty());
            start_turn(&tools);
            assert_eq!(names(&tools), [LIST_TOOL]);
            assert!(tools.executor(&ToolName::new(READ_TOOL)).is_none());
        }

        #[test]
        fn an_unbound_assembly_offers_nothing() {
            let tools = RemoteFolderTools::new(RemoteFolderChoice::default());
            assert!(choose(&tools, &FakeFolder::both()));
            start_turn(&tools);
            assert!(names(&tools).is_empty());
            assert!(tools.executor(&ToolName::new(READ_TOOL)).is_none());
            assert!(tools.admitted_tools(true, true).is_empty());
        }

        #[tokio::test]
        async fn an_ended_folder_takes_its_tools_and_running_executors_along() -> TestResult {
            let temp = tempfile::tempdir()?;
            let context = context(temp.path())?;
            for by_operator in [true, false] {
                let tools = bound(&AllowRuleSet::new());
                let folder = FakeFolder::both();
                assert!(choose(&tools, &folder));
                start_turn(&tools);
                let read = executor(&tools, READ_TOOL)?;
                if by_operator {
                    assert!(tools.choice().clear());
                    assert_eq!(tools.choice().status(), FolderStatus::None);
                } else {
                    folder.retire();
                    let target = folder.target().clone();
                    assert_eq!(tools.choice().status(), FolderStatus::Ended { target });
                }
                assert!(folder.is_retired());
                assert!(names(&tools).is_empty() && !tools.tool_source_is_current());
                let output = read
                    .execute(&context, &call(READ_TOOL, json!({"path": "a.txt"})))
                    .await?;
                assert!(matches!(output, ToolOutput::Error { message }
                    if message.contains("gate / notes") && message.contains("No local file")));
                assert_eq!(folder.calls.load(Ordering::SeqCst), 0);
            }
            Ok(())
        }

        #[test]
        fn only_the_latest_attempt_installs_its_folder() {
            let choice = RemoteFolderChoice::default();
            let cancel = CancelToken::new();
            let ticket = choice.begin(cancel.clone());
            assert_eq!(choice.status(), FolderStatus::Connecting);
            assert!(choice.clear());
            assert!(cancel.is_cancelled());
            let late = FakeFolder::both();
            assert!(!ticket.finish(Ok(Arc::clone(&late) as _)));
            assert!(late.is_retired());
            assert_eq!(choice.status(), FolderStatus::None);

            // An abandoned attempt leaves nothing, but not in a newer one's place.
            let abandoned = choice.begin(CancelToken::new());
            let newer = choice.begin(CancelToken::new());
            drop(abandoned);
            assert_eq!(choice.status(), FolderStatus::Connecting);
            drop(newer);
            assert_eq!(choice.status(), FolderStatus::None);

            let empty = FakeFolder::new(false, false, ToolOutput::text(""));
            assert!(
                !choice
                    .begin(CancelToken::new())
                    .finish(Ok(Arc::clone(&empty) as _))
            );
            assert!(empty.is_retired());
            assert!(matches!(choice.status(), FolderStatus::Failed(_)));
            assert!(choice.current().is_none());

            let kept = FakeFolder::both();
            assert!(
                choice
                    .begin(CancelToken::new())
                    .finish(Ok(Arc::clone(&kept) as _))
            );
            assert!(!kept.is_retired());
            drop(choice);
            assert!(kept.is_retired(), "the last owner ends the folder");
        }

        #[tokio::test]
        async fn a_deny_rule_counts_at_once_for_the_tool_and_its_local_counterpart() -> TestResult {
            let temp = tempfile::tempdir()?;
            let context = context(temp.path())?;
            for denied in ["fs.read", READ_TOOL] {
                let rules = AllowRuleSet::new();
                let tools = bound(&rules);
                let folder = FakeFolder::both();
                assert!(choose(&tools, &folder));
                start_turn(&tools);
                let read = executor(&tools, READ_TOOL)?;
                rules.add(ApprovalRule {
                    tool: denied.to_owned(),
                    pattern: None,
                    decision: RuleDecision::Deny,
                    scope: RuleScope::Session,
                });
                assert_eq!(names(&tools), [LIST_TOOL]);
                let output = read
                    .execute(&context, &call(READ_TOOL, json!({"path": "a.txt"})))
                    .await?;
                assert!(matches!(output, ToolOutput::Error { .. }));
                assert_eq!(folder.calls.load(Ordering::SeqCst), 0);
            }
            Ok(())
        }

        #[tokio::test]
        async fn results_name_their_source_and_a_failure_is_one_attempt() -> TestResult {
            let temp = tempfile::tempdir()?;
            let context = context(temp.path())?;
            let tools = bound(&AllowRuleSet::new());
            let folder = FakeFolder::both();
            assert!(choose(&tools, &folder));
            start_turn(&tools);
            let read = executor(&tools, READ_TOOL)?;
            for arguments in [
                json!({"path": "../x"}),
                json!({"path": "/x"}),
                json!({"path": ""}),
                json!({"path": "a", "root": "/"}),
                json!({"path": 1}),
                json!({}),
            ] {
                let placed = read
                    .execute_placed(&context, &call(READ_TOOL, arguments))
                    .await;
                assert!(matches!(placed.output, Ok(ToolOutput::Error { .. })));
                assert!(placed.placement.is_none());
            }
            let foreign = read
                .execute(&context, &call(LIST_TOOL, json!({"path": "a"})))
                .await?;
            assert!(matches!(foreign, ToolOutput::Error { .. }));
            assert_eq!(folder.calls.load(Ordering::SeqCst), 0);

            let placed = read
                .execute_placed(&context, &call(READ_TOOL, json!({"path": "a.txt"})))
                .await;
            assert_eq!(
                placed.placement,
                Some(ExecutionPlacement::Gateway {
                    node: Some("gate".to_owned()),
                })
            );
            let ToolOutput::Json { content } = placed.output? else {
                return Err("a result must name its source".into());
            };
            assert_eq!(
                content["target"],
                json!({"gateway": "gate", "session": "notes"})
            );
            assert_eq!(content["trust"], "untrusted");
            assert_eq!(content["result"], "remote text");

            let failing = FakeFolder::new(true, true, ToolOutput::error("the outcome is unknown."));
            assert!(choose(&tools, &failing));
            start_turn(&tools);
            let output = executor(&tools, READ_TOOL)?
                .execute(&context, &call(READ_TOOL, json!({"path": "a.txt"})))
                .await?;
            assert!(matches!(output, ToolOutput::Error { message } if message
                == "Remote folder gate / notes: the outcome is unknown. No local file was used."));
            assert_eq!(failing.calls.load(Ordering::SeqCst), 1);
            Ok(())
        }

        #[test]
        fn a_source_name_cannot_disguise_itself() {
            let target = FolderTarget {
                gateway: "ga\nte".to_owned(),
                fingerprint_hex: String::new(),
                session: "no\u{202e}tes".to_owned(),
            };
            assert_eq!(target.label(), "ga\u{fffd}te / no\u{fffd}tes");
        }
    }
}

/// The operator's control of the remote folder in a hosted session:
/// `/remote-workspace use|stop|status`. Every other call goes to the inner ops.
mod folder_ops {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use harw_protocol::session_wire::{
        CatalogGetParams, CatalogResult, CommandEffect, CommandEntry, CommandHint, CommandOrigin,
        CommandRunParams, CommandRunResult, CommandsListParams, CommandsListResult,
        ConfigGetParams, ConfigGetResult, ConfigResetParams, ConfigSetParams,
        MAX_CLIENT_MSG_ID_BYTES, MAX_COMMAND_LINE_BYTES, SecretPutParams, SecretPutResult,
        StepUpCancelParams, StepUpConfirmParams, refusal_codes,
    };
    use harw_session_host::driver::DriverFuture;
    use harw_session_host::{ClientIdentity, HostError, OpsCaller, OpsPort, OpsRun, OpsSession};
    use harw_types::cancel::CancelToken;
    use harw_types::{PermissionTier, SessionId};

    use super::RemoteFolders;
    use super::read_ops::{PhoneReadOps, unavailable};
    use super::remote_folder::{FolderStatus, LIST_TOOL, READ_TOOL, RemoteFolderOpener, plain};

    const NAME: &str = "remote-workspace";
    const USAGE: &str = "/remote-workspace use <absolute target.toml> | stop | status";
    /// Marks a command list with the entry above. The revision stays 16 hex digits.
    const REV_MARK: u64 = 0x7277_666f_6c64_6572;

    /// The commands of the desktop's own chats. The model cannot reach them.
    pub(crate) struct FolderOps {
        inner: Arc<dyn OpsPort>,
        admission: PhoneReadOps,
        folders: RemoteFolders,
        opener: RemoteFolderOpener,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum FolderCommand {
        Use(PathBuf),
        Stop,
        Status,
    }

    /// The folder command of `line`, `None` for any other command. The rest of
    /// a `use` line is one path, so blanks in it need no quotes.
    fn folder_command(line: &str) -> Option<Result<FolderCommand, &'static str>> {
        let line = line.trim();
        let rest = line.strip_prefix('/')?;
        let (name, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if !name.eq_ignore_ascii_case(NAME) {
            return None;
        }
        if line.len() > MAX_COMMAND_LINE_BYTES || line.chars().any(char::is_control) {
            return Some(Err(USAGE));
        }
        let rest = rest.trim();
        let (verb, path) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let path = path.trim();
        Some(match verb {
            "use" if Path::new(path).is_absolute() => Ok(FolderCommand::Use(PathBuf::from(path))),
            "stop" if path.is_empty() => Ok(FolderCommand::Stop),
            "status" if path.is_empty() => Ok(FolderCommand::Status),
            _ => Err(USAGE),
        })
    }

    /// Choosing what the agent may read steers it and approves a source. The
    /// desktop owner has no `control`.
    fn may_choose(caller: &OpsCaller) -> bool {
        caller.granted.steer && caller.granted.approve
    }

    fn answer(ok: bool, text: String) -> OpsRun {
        OpsRun::Done(CommandRunResult {
            ok,
            text,
            data: None,
            effect: if ok {
                CommandEffect::Applied
            } else {
                CommandEffect::Refused
            },
            reason_code: (!ok).then(|| refusal_codes::OP_FAILED.to_owned()),
            stepup: None,
        })
    }

    fn status_text(status: FolderStatus) -> String {
        match status {
            FolderStatus::None => "No remote folder is selected for this chat.".to_owned(),
            FolderStatus::Connecting => "The remote folder is still connecting.".to_owned(),
            FolderStatus::Selected {
                target,
                reads,
                lists,
            } => {
                let tools: Vec<&str> = [(reads, READ_TOOL), (lists, LIST_TOOL)]
                    .into_iter()
                    .filter_map(|(granted, name)| granted.then_some(name))
                    .collect();
                format!(
                    "Remote folder {}\nGateway fingerprint {}\nRead tools for this chat from its \
                     next message, as far as its rules allow them: {}",
                    target.label(),
                    plain(&target.fingerprint_hex),
                    tools.join(", "),
                )
            }
            FolderStatus::Ended { target } => format!(
                "The remote folder {} is no longer connected. Select it again to use it.",
                target.label(),
            ),
            FolderStatus::Failed(reason) => format!(
                "No remote folder is selected. The last attempt failed: {}",
                plain(&reason),
            ),
        }
    }

    fn entry() -> CommandEntry {
        let hint = |name: &str, args: &str, summary: &str| CommandHint {
            name: name.to_owned(),
            args: args.to_owned(),
            summary: summary.to_owned(),
        };
        CommandEntry {
            name: NAME.to_owned(),
            aliases: Vec::new(),
            summary: "Let the agent of this chat read a remote folder you select".to_owned(),
            usage: USAGE.to_owned(),
            domain: "execution".to_owned(),
            permission: PermissionTier::Operator,
            busy: "immediate".to_owned(),
            origin: CommandOrigin::Operation,
            remote: true,
            available: true,
            reason: None,
            reason_code: None,
            subcommands: vec![
                hint(
                    "use",
                    "<absolute target.toml>",
                    "Connect and select the folder",
                ),
                hint("stop", "", "End the selection"),
                hint("status", "", "Show the selected folder"),
            ],
        }
    }

    impl FolderOps {
        pub(crate) fn new(
            inner: Arc<dyn OpsPort>,
            admission: PhoneReadOps,
            folders: RemoteFolders,
            opener: RemoteFolderOpener,
        ) -> Self {
            Self {
                inner,
                admission,
                folders,
                opener,
            }
        }

        fn run(&self, session: &SessionId, command: FolderCommand) -> String {
            let choice = self.folders.choice(session);
            match command {
                FolderCommand::Use(path) => {
                    // The client waits only a few seconds for an answer and an
                    // Onion connection takes longer.
                    let cancel = CancelToken::new();
                    let ticket = choice.begin(cancel.clone());
                    let connecting = (self.opener)(path, cancel);
                    drop(tokio::spawn(async move {
                        let outcome = connecting.await;
                        let _ = ticket.finish(outcome);
                    }));
                    "Connecting to the remote folder. /remote-workspace status shows the result. \
                     What the agent reads there goes to the model of this chat."
                        .to_owned()
                }
                FolderCommand::Stop if choice.clear() => {
                    "The remote folder is no longer available to the agent.".to_owned()
                }
                FolderCommand::Stop => status_text(FolderStatus::None),
                FolderCommand::Status => status_text(choice.status()),
            }
        }
    }

    impl OpsPort for FolderOps {
        fn stepup_enabled(&self) -> bool {
            self.inner.stepup_enabled()
        }

        fn uia_stepup_enabled(&self, caller: &OpsCaller) -> bool {
            self.inner.uia_stepup_enabled(caller)
        }

        fn commands_list(
            &self,
            caller: OpsCaller,
            session: Option<OpsSession>,
            params: CommandsListParams,
        ) -> DriverFuture<'_, CommandsListResult> {
            Box::pin(async move {
                let offered = may_choose(&caller);
                let mut list = self.inner.commands_list(caller, session, params).await?;
                if offered {
                    list.commands.push(entry());
                    list.commands.sort_by(|a, b| a.name.cmp(&b.name));
                    if let Ok(rev) = u64::from_str_radix(&list.rev, 16) {
                        list.rev = format!("{:016x}", rev ^ REV_MARK);
                    }
                }
                Ok(list)
            })
        }

        fn command_run(
            &self,
            caller: OpsCaller,
            session: Option<OpsSession>,
            params: CommandRunParams,
        ) -> DriverFuture<'_, OpsRun> {
            Box::pin(async move {
                let Some(command) = folder_command(&params.line) else {
                    return self.inner.command_run(caller, session, params).await;
                };
                let session = self.admission.admit(&caller, session)?;
                if !may_choose(&caller) {
                    return Err(unavailable());
                }
                if params.client_msg_id.is_empty()
                    || params.client_msg_id.len() > MAX_CLIENT_MSG_ID_BYTES
                    || params.client_msg_id.chars().any(char::is_control)
                {
                    return Err(HostError::Protocol("Invalid command request ID".to_owned()));
                }
                Ok(match command {
                    Ok(command) => answer(true, self.run(&session.session_id, command)),
                    Err(usage) => answer(false, usage.to_owned()),
                })
            })
        }

        fn catalog_get(
            &self,
            caller: OpsCaller,
            session: Option<OpsSession>,
            params: CatalogGetParams,
        ) -> DriverFuture<'_, CatalogResult> {
            self.inner.catalog_get(caller, session, params)
        }

        fn config_get(
            &self,
            caller: OpsCaller,
            params: ConfigGetParams,
        ) -> DriverFuture<'_, ConfigGetResult> {
            self.inner.config_get(caller, params)
        }

        fn config_set(
            &self,
            caller: OpsCaller,
            params: ConfigSetParams,
        ) -> DriverFuture<'_, CommandRunResult> {
            self.inner.config_set(caller, params)
        }

        fn config_reset(
            &self,
            caller: OpsCaller,
            params: ConfigResetParams,
        ) -> DriverFuture<'_, CommandRunResult> {
            self.inner.config_reset(caller, params)
        }

        fn secret_put(
            &self,
            caller: OpsCaller,
            params: SecretPutParams,
        ) -> DriverFuture<'_, SecretPutResult> {
            self.inner.secret_put(caller, params)
        }

        fn stepup_confirm(
            &self,
            caller: OpsCaller,
            params: StepUpConfirmParams,
        ) -> DriverFuture<'_, CommandRunResult> {
            self.inner.stepup_confirm(caller, params)
        }

        fn stepup_cancel(
            &self,
            caller: OpsCaller,
            params: StepUpCancelParams,
        ) -> DriverFuture<'_, ()> {
            self.inner.stepup_cancel(caller, params)
        }

        fn connection_closed(&self, identity: &ClientIdentity) {
            self.inner.connection_closed(identity);
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Mutex;

        use harw_protocol::session_wire::ClientCaps;
        use harw_runtime::EntryKind;
        use harw_types::IngressSurface;

        use super::super::remote_folder::RemoteFolder;
        use super::super::remote_folder::tests::FakeFolder;
        use super::*;
        use crate::LocalOwner;
        use crate::operator_ops::OperatorOps;

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
        type Answer = tokio::sync::oneshot::Receiver<Arc<dyn RemoteFolder>>;

        fn owner() -> LocalOwner {
            LocalOwner::new("uid:1", PermissionTier::Owner)
        }

        fn read_ops() -> PhoneReadOps {
            PhoneReadOps::new(
                owner().actor(),
                crate::runtime_spec(
                    EntryKind::SessionHost,
                    Path::new("/nonexistent/home"),
                    Path::new("/nonexistent/workspace"),
                    owner().principal(IngressSurface::Tui),
                ),
                None,
                PathBuf::from("/nonexistent/sessions"),
            )
        }

        /// Ops whose opener waits for `answer`.
        fn ops(answer: Answer) -> FolderOps {
            let answer = Mutex::new(Some(answer));
            let opener: RemoteFolderOpener = Arc::new(move |_path, _cancel| {
                let answer = answer.lock().ok().and_then(|mut answer| answer.take());
                Box::pin(async move {
                    match answer {
                        Some(answer) => answer.await.map_err(|_| "no gateway".to_owned()),
                        None => Err("connected twice".to_owned()),
                    }
                })
            });
            FolderOps::new(
                Arc::new(OperatorOps::new(read_ops())),
                read_ops(),
                RemoteFolders::PerSession(Arc::default()),
                opener,
            )
        }

        fn caller(identity: ClientIdentity, granted: ClientCaps) -> OpsCaller {
            OpsCaller {
                identity,
                granted,
                tier: harw_session_host::tier_for_caps(granted),
                profile_tenant: None,
                uia_stepup: false,
            }
        }

        async fn run_as(
            ops: &FolderOps,
            caller: OpsCaller,
            session: &SessionId,
            line: &str,
        ) -> Result<CommandRunResult, HostError> {
            let session = OpsSession {
                session_id: session.clone(),
                hosted: true,
                model: None,
            };
            let params = CommandRunParams {
                session_id: None,
                line: line.to_owned(),
                client_msg_id: "m-1".to_owned(),
            };
            match ops.command_run(caller, Some(session), params).await? {
                OpsRun::Done(result) => Ok(result),
                OpsRun::Session { .. } => Err(HostError::NotFound),
            }
        }

        #[test]
        fn a_line_is_one_command_with_one_absolute_path() {
            assert_eq!(folder_command("/usage"), None);
            assert_eq!(folder_command("remote-workspace status"), None);
            assert_eq!(
                folder_command("/Remote-Workspace use  /my targets/a.toml "),
                Some(Ok(FolderCommand::Use(PathBuf::from("/my targets/a.toml"))))
            );
            assert_eq!(
                folder_command("/remote-workspace stop"),
                Some(Ok(FolderCommand::Stop))
            );
            for line in [
                "/remote-workspace",
                "/remote-workspace use a.toml",
                "/remote-workspace use",
                "/remote-workspace stop now",
                "/remote-workspace read /a.toml b",
                "/remote-workspace use /a\u{7}.toml",
            ] {
                assert_eq!(folder_command(line), Some(Err(USAGE)), "{line:?}");
            }
        }

        #[tokio::test]
        async fn the_owner_selects_without_waiting_and_per_session() -> TestResult {
            let (connected, answer) = tokio::sync::oneshot::channel();
            let ops = ops(answer);
            let owner = || caller(owner().identity(), ClientCaps::OPERATE);
            let (id, other) = (SessionId::new(), SessionId::new());
            // The gateway has not answered yet.
            let result = run_as(&ops, owner(), &id, "/remote-workspace use /secret.toml").await?;
            assert!(result.ok && !result.text.contains("secret"));
            assert_eq!(ops.folders.choice(&id).status(), FolderStatus::Connecting);

            let folder = FakeFolder::both();
            connected
                .send(Arc::clone(&folder) as Arc<dyn RemoteFolder>)
                .map_err(|_| "nobody waits")?;
            for _ in 0..500 {
                if ops.folders.choice(&id).current().is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            let status = run_as(&ops, owner(), &id, "/remote-workspace status").await?;
            assert!(status.text.contains("gate / notes") && status.text.contains(READ_TOOL));
            assert_eq!(ops.folders.choice(&other).status(), FolderStatus::None);

            assert!(
                run_as(&ops, owner(), &id, "/remote-workspace stop")
                    .await?
                    .ok
            );
            assert!(folder.is_retired());
            let bad = run_as(&ops, owner(), &id, "/remote-workspace use a.toml").await?;
            assert!(!bad.ok && bad.effect == CommandEffect::Refused);
            Ok(())
        }

        #[tokio::test]
        async fn nobody_else_selects_and_other_commands_pass_through() -> TestResult {
            let (_connected, answer) = tokio::sync::oneshot::channel();
            let ops = ops(answer);
            let id = SessionId::new();
            let foreign = LocalOwner::new("uid:2", PermissionTier::Owner).identity();
            for caller in [
                caller(owner().identity(), ClientCaps::OBSERVE),
                caller(foreign, ClientCaps::ALL),
            ] {
                assert!(matches!(
                    run_as(&ops, caller, &id, "/remote-workspace use /a.toml").await,
                    Err(HostError::Denied(_))
                ));
            }
            assert_eq!(ops.folders.choice(&id).status(), FolderStatus::None);

            let session = || {
                Some(OpsSession {
                    session_id: SessionId::new(),
                    hosted: true,
                    model: None,
                })
            };
            let list = |granted| {
                ops.commands_list(
                    caller(owner().identity(), granted),
                    session(),
                    CommandsListParams::default(),
                )
            };
            let offered = list(ClientCaps::OPERATE).await?;
            let plain = list(ClientCaps::OBSERVE).await?;
            assert!(offered.commands.iter().any(|entry| entry.name == NAME));
            assert!(!plain.commands.iter().any(|entry| entry.name == NAME));
            assert!(offered.commands.is_sorted_by(|a, b| a.name <= b.name));

            let operator = || caller(owner().identity(), ClientCaps::OPERATE);
            let inner = OperatorOps::new(read_ops())
                .command_run(
                    operator(),
                    session(),
                    CommandRunParams {
                        session_id: None,
                        line: "/no-such-command".to_owned(),
                        client_msg_id: "m-1".to_owned(),
                    },
                )
                .await;
            let outer = run_as(&ops, operator(), &id, "/no-such-command").await;
            match (inner, outer) {
                (Ok(OpsRun::Done(inner)), Ok(outer)) => assert_eq!(inner, outer),
                (Err(inner), Err(outer)) => assert_eq!(inner.to_string(), outer.to_string()),
                _ => return Err("the inner ops did not decide".into()),
            }
            Ok(())
        }
    }
}

/// Where the chosen folder of a hosted session comes from.
#[derive(Clone)]
enum RemoteFolders {
    /// One choice for every session of this host (the phone).
    Host(RemoteFolderChoice),
    /// Every session has its own choice, which may be older than its core.
    PerSession(Arc<Mutex<HashMap<SessionId, RemoteFolderChoice>>>),
}

impl RemoteFolders {
    fn choice(&self, session: &SessionId) -> RemoteFolderChoice {
        match self {
            Self::Host(choice) => choice.clone(),
            Self::PerSession(choices) => choices
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(session.clone())
                .or_default()
                .clone(),
        }
    }

    /// Ends every choice.
    fn clear(&self) {
        match self {
            Self::Host(choice) => {
                choice.clear();
            }
            Self::PerSession(choices) => {
                let choices: Vec<_> = choices
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .drain()
                    .map(|(_, choice)| choice)
                    .collect();
                for choice in choices {
                    choice.clear();
                }
            }
        }
    }
}

/// How the sessions of a [`LocalHost`] get a remote folder.
enum FolderSource {
    None,
    /// The embedder holds the one choice.
    Host(RemoteFolderChoice),
    /// The operator chooses per session with a command.
    Operator(RemoteFolderOpener),
}

/// Core session factory over one runtime assembly per hosted session (see
/// module docs).
pub struct LocalCoreFactory {
    model: Arc<dyn ModelProvider>,
    store: Arc<dyn StateStore>,
    /// Root of `store`; its metadata says whether a session names a folder.
    sessions_root: PathBuf,
    base_spec: RuntimeSpec,
    /// Actor of the local owner; the fallback approval actor.
    owner_actor: ApprovalActor,
    /// Rights ceiling; the connection's tier cuts it, never widens it.
    rights: HostRights,
    /// Approval actor override (remote ingress: the one device allowed to
    /// resolve approvals). `None` = the creator's actor, else the owner's.
    actor: Option<ApprovalActor>,
    /// Extra assembly contributors (e.g. the phone's device tools), applied to
    /// every hosted session after the default ones.
    contributors: Vec<Arc<dyn AssemblyContributor>>,
    /// Model-visible tool surface; `None` = every registered tool.
    surface: Option<ToolSurface>,
    /// Working directory per session (project folder). Without an answer
    /// [`session_workdir`] decides between `base_spec.cwd` and a refusal.
    session_cwd: Option<SessionCwdResolver>,
    durable_model_notices: bool,
    /// Ledger of the sessions' child agents; `None` = no background agents.
    agent_jobs: Option<Arc<JobStore>>,
    /// Host state directory with the records a title job checks; `None` = the
    /// chats never name themselves.
    title_records: Option<PathBuf>,
    /// The remote folders the operator chose; `None` = no such tools.
    remote_folders: Option<RemoteFolders>,
}

/// Resolves the working directory of a hosted session (its project folder).
/// `None` = no folder resolved: a session that names one is then refused, one
/// that names none keeps the default workspace (see [`session_workdir`]).
pub type SessionCwdResolver = Arc<dyn Fn(&SessionId) -> Option<PathBuf> + Send + Sync>;

impl std::fmt::Debug for LocalCoreFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCoreFactory").finish_non_exhaustive()
    }
}

/// Binds the approval actor of the root session (see module docs).
///
/// Fails closed: a session without a spawn context would keep the core's own
/// actor, which differs from the connection's, and every approval would hang.
fn with_operator_actor(
    session: AgentSession,
    actor: ApprovalActor,
) -> Result<AgentSession, DriverBridgeError> {
    let mut context = session.spawn_context().cloned().ok_or_else(|| {
        DriverBridgeError::Runtime(
            "hosted session has no spawn context to bind the approval actor to".to_owned(),
        )
    })?;
    context.approval_actor = Some(actor);
    Ok(session.with_spawn_context(context))
}

/// Makes `agent` the root definition of `spec`; `None` leaves the spec alone.
///
/// # Errors
/// An embedded agent is the root already and keeps its own manifest.
pub fn choose_agent(spec: &mut RuntimeSpec, agent: Option<&str>) -> Result<(), DriverBridgeError> {
    let Some(agent) = agent else {
        return Ok(());
    };
    if spec.embedded.is_some() {
        return Err(DriverBridgeError::Runtime(
            "an embedded agent cannot be combined with a chosen agent".to_owned(),
        ));
    }
    spec.active_agent = Some(agent.to_owned());
    Ok(())
}

/// Lets the auto mode ask the user for a child's approval: the session driver
/// relays it to the clients of the hosted session.
pub fn enable_child_relay(assembly: &RuntimeAssembly) {
    if assembly.spawner().is_some()
        && let Some(auto) = assembly.auto_mode()
    {
        auto.set_child_relay_available(true);
    }
}

/// The title job of a hosted session, for [`CoreSession::title_job`]. `None`
/// when the user switched `[session] title_generation` off.
///
/// `model` is the session's own provider, `sessions_root` the common store and
/// `host_state_dir` the directory of the host's records. Call it after the
/// assembly is built, because the build binds the session to its project. A
/// binding that cannot be read counts as a project with its own memory: then
/// only the chat's own model or an explicit choice sees the text.
///
/// The chat's own model is the one selected in the session, else the one its
/// turns use without a selection: the pin of `model` or, for a router, which
/// has none, the configured `default_model` of its default provider.
#[must_use]
pub fn hosted_title_job(
    assembly: &RuntimeAssembly,
    model: &Arc<dyn ModelProvider>,
    sessions_root: &Path,
    host_state_dir: &Path,
    session_id: &SessionId,
) -> Option<TitleJob> {
    let config = assembly.config();
    if !config.harness.session.title_generation {
        return None;
    }
    let own_memory = !matches!(
        harw_session_store::session_part(sessions_root, session_id),
        Ok(None)
    );
    let own_model = model
        .pinned_model_id()
        .or_else(|| config.harness.default_model.clone());
    let records = RecordStore::new(host_state_dir);
    let id = session_id.clone();
    let job = HostedTitleJob {
        store_root: sessions_root.to_path_buf(),
        session_id: session_id.clone(),
        provider: Arc::new(harw_core::UsageReportingProvider::new(
            Arc::clone(model),
            assembly.agent_events().clone(),
            session_id.clone(),
            "title",
        )),
        pin: hosted_title_model_selection(config, own_memory),
        still_open: Arc::new(move || is_untitled_and_open(&records, &id)),
    };
    Some(Box::new(move |prompt: TitlePrompt| {
        job.spawn(prompt.first_message, prompt.model.or(own_model));
    }))
}

/// Whether the host knows `id` as an open chat a person started and nobody
/// named. A title given at creation is only in this record. A record that is
/// missing or cannot be read counts as no.
fn is_untitled_and_open(records: &RecordStore, id: &SessionId) -> bool {
    matches!(records.load(id), Ok(Some(record))
        if record.title.is_none()
            && record.fresh_human_origin
            && record.owner_agent.is_none()
            && record.state != harw_protocol::HostedState::Closed)
}

fn hosted_thread(session_id: &SessionId) -> ThreadRef {
    ThreadRef::from_str(format!("session-host:{}", session_id.as_str()))
}

impl LocalCoreFactory {
    /// Factory over `model`, persisting transcripts under `sessions_root`.
    /// `base_spec` is the spec every session starts from (its principal is
    /// the fallback when no execution admission is given), `owner_actor` the
    /// local owner's approval actor.
    #[must_use]
    pub fn new(
        model: Arc<dyn ModelProvider>,
        sessions_root: &Path,
        base_spec: RuntimeSpec,
        owner_actor: ApprovalActor,
    ) -> Self {
        Self {
            model,
            store: Arc::new(TranscriptStateStore::new(
                TranscriptStore::new(sessions_root),
                hosted_thread,
            )),
            sessions_root: sessions_root.to_path_buf(),
            base_spec,
            owner_actor,
            rights: HostRights::operator(),
            actor: None,
            contributors: Vec::new(),
            surface: None,
            session_cwd: None,
            durable_model_notices: false,
            agent_jobs: None,
            title_records: None,
            remote_folders: None,
        }
    }

    /// Lets a chat name itself after its first completed turn. The records
    /// below `host_state_dir` say whether it is still open and untitled. Not
    /// for a model that picks its route by the running turn (see module docs).
    #[must_use]
    pub fn with_title_records(mut self, host_state_dir: PathBuf) -> Self {
        self.title_records = Some(host_state_dir);
        self
    }

    /// Runs the sessions' child agents as durable jobs in `jobs`.
    #[must_use]
    pub fn with_agent_job_store(mut self, jobs: Arc<JobStore>) -> Self {
        self.agent_jobs = Some(jobs);
        self
    }

    /// Runs each session in the directory `resolver` names for it (its
    /// project folder). Without an answer a session that names a folder is
    /// refused; one that names none keeps the default workspace.
    #[must_use]
    pub fn with_session_cwd(mut self, resolver: SessionCwdResolver) -> Self {
        self.session_cwd = Some(resolver);
        self
    }

    /// Narrows the tools the model sees in every hosted session.
    #[must_use]
    pub fn with_tool_surface(mut self, surface: ToolSurface) -> Self {
        self.surface = Some(surface);
        self
    }

    /// Adds an assembly contributor (extra tools) to every hosted session.
    #[must_use]
    pub fn with_contributor(mut self, contributor: Arc<dyn AssemblyContributor>) -> Self {
        self.contributors.push(contributor);
        self
    }

    /// Binds the sessions' approval actor to `actor` (designated approver of
    /// a remote ingress) instead of the creator or the local owner.
    #[must_use]
    pub fn with_actor(mut self, actor: ApprovalActor) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Hosts the sessions for a connection of `tier` (rights are cut to
    /// `permissions_for_tier(tier)`).
    #[must_use]
    pub fn with_tier(mut self, tier: PermissionTier) -> Self {
        self.rights.tier = tier;
        self
    }

    /// Replaces the whole rights ceiling.
    #[must_use]
    pub fn with_rights(mut self, rights: HostRights) -> Self {
        self.rights = rights;
        self
    }

    /// Refuses an isolated project if this host keeps its sessions elsewhere
    /// than the profile: the assembly binds a session in the profile's store,
    /// and the transcript of this host would not follow it.
    fn check_project_store(&self, cwd: &Path) -> Result<(), DriverBridgeError> {
        if projects::lacks_profile_store(&self.base_spec.home, cwd, &self.sessions_root) {
            return Err(DriverBridgeError::Runtime(FOREIGN_SESSION_STORE.to_owned()));
        }
        Ok(())
    }

    fn build_authorized(
        &self,
        session_id: &SessionId,
        _title: Option<&str>,
        wiring: SessionWiring,
        admission: Option<&ExecutionAdmission>,
    ) -> Result<CoreSession, DriverBridgeError> {
        let principal = admission
            .map(|admission| admission.principal_with_ceiling(self.rights.tier))
            .unwrap_or_else(|| self.base_spec.principal.clone());
        let mut spec = RuntimeSpec {
            principal,
            ..self.base_spec.clone()
        };
        spec.cwd = session_workdir(
            &self.sessions_root,
            session_id,
            self.session_cwd
                .as_ref()
                .and_then(|resolve| resolve(session_id)),
            &self.base_spec.cwd,
        )?;
        self.check_project_store(&spec.cwd)?;
        choose_agent(&mut spec, wiring.agent.as_deref())?;
        let chosen = wiring.agent.is_some();
        let mut builder = RuntimeAssembly::builder(spec)
            .model(ModelSource::Override(Arc::clone(&self.model)))
            .stores(RuntimeStores {
                state_store: Arc::clone(&self.store),
                job_store: None,
                approval_store: None,
            })
            .session_events(wiring.event_tx.clone())
            .root_session_id(session_id.clone())
            // Rights follow the connection's tier: the entry's `{R, W, X}`
            // ceiling is cut, never widened.
            .narrowing(RuntimeNarrowing {
                write_scope: self.rights.write_scope.clone(),
                registry_profile: RegistryProfile::Full,
                identity: IdentityOverrides::default(),
                permissions: permissions_for_tier(
                    admission.map_or(self.rights.tier, |admission| {
                        self.rights.tier.min(admission.maximum_tier())
                    }),
                ),
                workspace_root: self.rights.workspace_root.clone(),
            });
        for contributor in &self.contributors {
            builder = builder.contributor(Arc::clone(contributor));
        }
        let folder_tools = self
            .remote_folders
            .as_ref()
            .map(|folders| RemoteFolderTools::new(folders.choice(session_id)));
        if let Some(tools) = &folder_tools {
            builder = builder.contributor(tools.contributor());
        }
        if let Some(jobs) = &self.agent_jobs {
            builder = builder.agent_job_store(Arc::clone(jobs));
        }
        let assembly = builder.build().map_err(assembly_error)?;
        enable_child_relay(&assembly);
        let root = assembly
            .new_root_session(session_id.clone(), wiring.event_tx, wiring.turn_tx, None)
            .map_err(assembly_error)?;
        // A configured designated approver is host policy (remote ingress).
        // Otherwise bind approvals to the authenticated creator actor, and
        // without an admission to the local owner.
        let actor = self
            .actor
            .clone()
            .or_else(|| admission.map(|admission| admission.approval_actor().clone()))
            .unwrap_or_else(|| self.owner_actor.clone());
        let mut session = with_operator_actor(root.session, actor)?;
        if self.durable_model_notices {
            session.enable_durable_model_notices();
        }
        if let Some(surface) = &self.surface {
            // It narrows the default root; a chosen agent brings its own tools.
            if !chosen {
                let activation = session.activation_mut();
                activation.set_profile(harw_core::ToolProfile::Minimal);
                for name in &surface.allow {
                    activation.enable_tool(harw_tools::ToolName::new(name.as_str()));
                }
            }
            session.set_compact_tool_schemas(true);
        }
        if let Some(tools) = &folder_tools {
            // After the surface: it decides whether the session reads files.
            tools.bind_session(&assembly, &mut session);
        }
        let title_job = self.title_records.as_deref().and_then(|records| {
            hosted_title_job(
                &assembly,
                &self.model,
                &self.sessions_root,
                records,
                session_id,
            )
        });
        Ok(CoreSession {
            session,
            model: Arc::clone(&self.model),
            store: Arc::clone(&self.store),
            spawner: assembly.spawner().cloned(),
            agent_jobs: assembly.agent_job_ledger().cloned(),
            title_job,
        })
    }
}

impl CoreSessionFactory for LocalCoreFactory {
    fn archive_state_store(&self) -> Option<&dyn StateStore> {
        Some(self.store.as_ref())
    }

    fn agent_job_store(&self) -> Option<Arc<JobStore>> {
        self.agent_jobs.clone()
    }

    fn build(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
        wiring: SessionWiring,
    ) -> Result<CoreSession, DriverBridgeError> {
        self.build_authorized(session_id, title, wiring, None)
    }

    fn build_with_execution(
        &self,
        session_id: &SessionId,
        title: Option<&str>,
        wiring: SessionWiring,
        admission: &ExecutionAdmission,
    ) -> Result<CoreSession, DriverBridgeError> {
        self.build_authorized(session_id, title, wiring, Some(admission))
    }
}

/// Creates `dir` (recursively) owner-only (`0700` on unix). An empty path is
/// a no-op.
///
/// # Errors
/// `"<path>: <io error>"` when the directory cannot be created.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        // `recursive` applies the mode to every directory it creates; an
        // existing directory is left as it is (the daemon refuses an insecure one).
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|error| format!("{}: {error}", dir.display()))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))
    }
}

/// The durable transcript and approval adapters of a host.
pub struct DurableStores {
    /// Durable transcripts below the sessions root.
    pub transcripts: Arc<DurableTranscripts>,
    /// Durable approvals below the sessions root.
    pub approvals: Arc<DurableApprovals>,
}

impl std::fmt::Debug for DurableStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableStores").finish_non_exhaustive()
    }
}

/// Opens the durable stores with the start-up recovery: the transcript tails
/// of every persisted hosted session are repaired before the host opens.
///
/// # Errors
/// A readable message when a store cannot be opened or recovered.
pub fn open_durable_stores(
    sessions_root: &Path,
    host_state_dir: &Path,
) -> Result<DurableStores, String> {
    let transcripts =
        DurableTranscripts::open(sessions_root).map_err(|error| format!("transcripts: {error}"))?;
    let persisted_sessions = RecordStore::new(host_state_dir)
        .list()
        .map_err(|error| format!("hosted session records: {error}"))?;
    let persisted_ids: Vec<_> = persisted_sessions
        .into_iter()
        .map(|record| record.session_id)
        .collect();
    transcripts
        .repair_tails(&persisted_ids)
        .map_err(|error| format!("transcript startup recovery: {error}"))?;
    let approvals =
        DurableApprovals::open(sessions_root).map_err(|error| format!("approvals: {error}"))?;
    Ok(DurableStores {
        transcripts: Arc::new(transcripts),
        approvals: Arc::new(approvals),
    })
}

/// Tenant of the on-device share (the local owner sees every row).
const LOCAL_TENANT: &str = "phone";

/// Layout and policy of a local host.
#[derive(Clone, Debug)]
pub struct LocalHostConfig {
    /// The harw home (config, trust) the hosted sessions assemble from.
    pub home: PathBuf,
    /// Workspace the hosted sessions are bound to.
    pub workspace: PathBuf,
    /// State directory (host records, transcripts, approvals).
    pub state_dir: PathBuf,
    /// The owner the sessions belong to.
    pub owner: LocalOwner,
    /// Rights ceiling of the hosted sessions.
    pub rights: HostRights,
}

impl LocalHostConfig {
    /// Transcripts and approvals: `<state_dir>/sessions`.
    #[must_use]
    pub fn sessions_root(&self) -> PathBuf {
        self.state_dir.join(SESSIONS_DIR_NAME)
    }

    /// Host records: `<state_dir>/host`.
    #[must_use]
    pub fn host_state_dir(&self) -> PathBuf {
        self.state_dir.join(HOST_DIR_NAME)
    }

    /// The core session factory of this layout over `model`.
    #[must_use]
    pub fn core_factory(&self, model: Arc<dyn ModelProvider>) -> LocalCoreFactory {
        LocalCoreFactory::new(
            model,
            &self.sessions_root(),
            runtime_spec(
                EntryKind::SessionHost,
                &self.home,
                &self.workspace,
                self.owner.principal(IngressSurface::Tui),
            ),
            self.owner.actor(),
        )
        .with_rights(self.rights.clone())
    }
}

/// Failures of the local host.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LocalHostError {
    /// A directory, a durable store or the driver could not be set up.
    #[error("local host setup: {0}")]
    Setup(String),
    /// The session host refused to open or to connect.
    #[error("local host: {0}")]
    Host(String),
}

/// The agent library of a profile: the built-in roster plus the custom
/// definitions found in the config `layers` (home layer, then profile layer).
/// A config that cannot be read leaves the built-in roster alone. `active`
/// marks `harness.active_agent_definition`. Shared by the gateway and the app.
#[must_use]
pub fn agent_library(layers: &[PathBuf]) -> Vec<harw_protocol::session_wire::AgentDefinition> {
    use harw_registry_defaults::RosterSource;
    let config = harw_config::discover_config(layers).ok();
    let agents = config
        .as_ref()
        .and_then(|config| harw_registry_defaults::ConfigAgents::from_config(config).ok())
        .unwrap_or_default();
    let active = config
        .as_ref()
        .and_then(|config| config.harness.active_agent_definition.clone());
    let roster = harw_registry_defaults::embedded_agents::builtin_agent_definitions(
        &agents.executable_agents,
    )
    .ok()
    .and_then(|builtin| harw_registry_defaults::AgentRoster::from_config(&builtin, &agents).ok());
    let Some(roster) = roster else {
        return Vec::new();
    };
    let mut rows: Vec<_> = roster
        .entries()
        .map(|entry| harw_protocol::session_wire::AgentDefinition {
            name: entry.name.clone(),
            role: harw_core::delegation_visibility::role_label(entry.role).to_owned(),
            description: entry
                .description
                .as_deref()
                .and_then(|text| text.lines().next())
                .map(str::to_owned),
            model: None,
            source: match entry.source {
                RosterSource::BuiltIn => "builtin".to_owned(),
                RosterSource::Custom { .. } => "custom".to_owned(),
            },
            read_only: entry.read_only,
            active: active.as_deref() == Some(entry.name.as_str()),
        })
        .collect();
    rows.sort_by(|a, b| {
        (a.source.as_str(), a.name.as_str()).cmp(&(b.source.as_str(), b.name.as_str()))
    });
    rows
}

/// What the owner's profile share of a host covers.
enum ProfileFolders {
    /// No share.
    None,
    /// The sessions of this state directory, without projects.
    SessionsOnly,
    /// Every folder below this root is a project.
    Projects(PathBuf),
}

impl ProfileFolders {
    fn projects(root: Option<PathBuf>) -> Self {
        root.map_or(Self::None, Self::Projects)
    }
}

/// Resolves a child agent to the hosted session whose subtree it belongs to.
/// `None`: no child agent of a session that runs here.
pub type AgentRootLookup = Arc<dyn Fn(&SessionId) -> Option<SessionId> + Send + Sync>;

/// A running in-process session host.
pub struct LocalHost {
    host: SessionHost,
    owner: LocalOwner,
    state_dir: PathBuf,
    /// Weak: the model may hold a lookup, and the runtime holds the model.
    core: Weak<HarwCoreRuntime>,
    /// The chosen remote folders, which end with the host.
    remote_folders: Option<RemoteFolders>,
}

impl std::fmt::Debug for LocalHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalHost").finish_non_exhaustive()
    }
}

impl LocalHost {
    /// Opens the host of `config` over `model`.
    ///
    /// Synchronous. Needs no tokio context and spawns no task. Async callers
    /// use `spawn_blocking`.
    ///
    /// # Errors
    /// [`LocalHostError::Setup`] when a directory, a store or the driver
    /// cannot be set up, [`LocalHostError::Host`] when the host does not open.
    pub fn open(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
    ) -> Result<Self, LocalHostError> {
        Self::open_with_contributors(config, model, Vec::new())
    }

    /// Like [`Self::open`], with extra assembly contributors (extra tools)
    /// mounted on every hosted session.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub fn open_with_contributors(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
    ) -> Result<Self, LocalHostError> {
        Self::open_with_surface(config, model, contributors, None)
    }

    /// Like [`Self::open_with_contributors`], with the model-visible tool
    /// surface narrowed to `surface` (`None` = every registered tool).
    ///
    /// # Errors
    /// As [`Self::open`].
    pub fn open_with_surface(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
        surface: Option<ToolSurface>,
    ) -> Result<Self, LocalHostError> {
        Self::open_with_projects(config, model, contributors, surface, None)
    }

    /// Like [`Self::open_with_surface`], with a folder-based project index:
    /// every folder below `projects_root` is a project (`None` = no projects).
    /// Sessions can be created in a project and then run in its folder.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub fn open_with_projects(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
        surface: Option<ToolSurface>,
        projects_root: Option<PathBuf>,
    ) -> Result<Self, LocalHostError> {
        let profile = ProfileFolders::projects(projects_root);
        Self::open_project_host(
            config,
            model,
            contributors,
            surface,
            profile,
            false,
            FolderSource::None,
        )
    }

    /// Opens the embedded phone host with the observer-only command catalogue.
    ///
    /// # Errors
    /// As [`Self::open_with_projects`].
    pub fn open_phone_with_projects(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
        surface: Option<ToolSurface>,
        projects_root: Option<PathBuf>,
    ) -> Result<Self, LocalHostError> {
        Self::open_phone_with_remote_folder(
            config,
            model,
            contributors,
            surface,
            projects_root,
            None,
        )
    }

    /// Like [`Self::open_phone_with_projects`], with the remote folder the
    /// owner chose in the app as read tools of every session. `folder` is the
    /// choice itself, so a folder chosen later counts from the next turn.
    ///
    /// # Errors
    /// As [`Self::open_with_projects`].
    pub fn open_phone_with_remote_folder(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
        surface: Option<ToolSurface>,
        projects_root: Option<PathBuf>,
        folder: Option<RemoteFolderChoice>,
    ) -> Result<Self, LocalHostError> {
        let profile = ProfileFolders::projects(projects_root);
        let folders = folder.map_or(FolderSource::None, FolderSource::Host);
        Self::open_project_host(config, model, contributors, surface, profile, true, folders)
    }

    /// Open a desktop in-process client using the same read-only catalogue
    /// and durable notices as the embedded client. It also serves the model
    /// list and the allow-listed settings; a change needs control and approve
    /// plus a confirmation. The caller must keep
    /// exclusive custody of the state directory until host shutdown.
    ///
    /// The owner can rename and fork the sessions of this state directory.
    /// There are no projects: every session runs in `config.workspace`.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub fn open_client(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
    ) -> Result<Self, LocalHostError> {
        Self::open_desktop(config, model, FolderSource::None)
    }

    /// Like [`Self::open_client`], where the owner can also choose a remote
    /// folder per session with `/remote-workspace`. `opener` connects it.
    ///
    /// # Errors
    /// As [`Self::open`].
    pub fn open_client_with_remote_folders(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        opener: RemoteFolderOpener,
    ) -> Result<Self, LocalHostError> {
        Self::open_desktop(config, model, FolderSource::Operator(opener))
    }

    fn open_desktop(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        folders: FolderSource,
    ) -> Result<Self, LocalHostError> {
        Self::open_project_host(
            config,
            model,
            Vec::new(),
            None,
            ProfileFolders::SessionsOnly,
            true,
            folders,
        )
    }

    fn open_project_host(
        config: LocalHostConfig,
        model: Arc<dyn ModelProvider>,
        contributors: Vec<Arc<dyn AssemblyContributor>>,
        surface: Option<ToolSurface>,
        profile: ProfileFolders,
        embedded_phone: bool,
        folders: FolderSource,
    ) -> Result<Self, LocalHostError> {
        std::fs::create_dir_all(&config.workspace).map_err(|error| {
            LocalHostError::Setup(format!("{}: {error}", config.workspace.display()))
        })?;
        let sessions_root = config.sessions_root();
        let host_state_dir = config.host_state_dir();
        private_dir(&config.state_dir).map_err(LocalHostError::Setup)?;
        private_dir(&sessions_root).map_err(LocalHostError::Setup)?;
        private_dir(&host_state_dir).map_err(LocalHostError::Setup)?;
        let stores =
            open_durable_stores(&sessions_root, &host_state_dir).map_err(LocalHostError::Setup)?;
        // One ledger: the overview shows the jobs the sessions start.
        let agent_jobs = Arc::new(JobStore::new(&config.state_dir));
        let mut factory = config
            .core_factory(model)
            .with_agent_job_store(Arc::clone(&agent_jobs));
        factory.durable_model_notices = embedded_phone;
        for contributor in contributors {
            factory = factory.with_contributor(contributor);
        }
        if let Some(surface) = surface {
            factory = factory.with_tool_surface(surface);
        }
        // Only `open_client` shares sessions without projects.
        let desktop = matches!(profile, ProfileFolders::SessionsOnly);
        // Never for the embedded phone host (see "Titles" in the module docs).
        if desktop {
            factory = factory.with_title_records(host_state_dir.clone());
        }
        let index = match profile {
            ProfileFolders::None => None,
            // Every session runs in the workspace, so the factory keeps its
            // own default and no resolver is needed.
            ProfileFolders::SessionsOnly => Some(Arc::new(FolderProfileIndex::sessions_only(
                sessions_root.clone(),
                config.workspace.clone(),
            ))),
            ProfileFolders::Projects(root) => {
                // Best effort: a missing folder is created on first use.
                let _ = std::fs::create_dir_all(&root);
                let index = Arc::new(
                    FolderProfileIndex::new(sessions_root.clone(), root)
                        .with_project_memory(&config.home),
                );
                // Before the host opens: no session runs yet.
                index.resume_project_memory();
                let resolver = Arc::clone(&index);
                factory = factory.with_session_cwd(Arc::new(move |id: &SessionId| {
                    harw_session_host::ProfileIndex::workdir(&*resolver, id)
                        .ok()
                        .flatten()
                }));
                Some(index)
            }
        };
        let new_read_ops = || {
            read_ops::PhoneReadOps::new(
                config.owner.actor(),
                factory.base_spec.clone(),
                factory.session_cwd.clone(),
                sessions_root.clone(),
            )
        };
        let read_ops = embedded_phone.then(new_read_ops);
        let (remote_folders, folder_ops) = match folders {
            FolderSource::None => (None, None),
            FolderSource::Host(choice) => (Some(RemoteFolders::Host(choice)), None),
            FolderSource::Operator(opener) => {
                let folders = RemoteFolders::PerSession(Arc::default());
                (
                    Some(folders.clone()),
                    Some((new_read_ops(), folders, opener)),
                )
            }
        };
        factory.remote_folders = remote_folders.clone();
        let driver_config = CoreDriverConfig::new(sessions_root);
        let core = Arc::new(HarwCoreRuntime::new(
            Arc::new(factory),
            &driver_config.sessions_root,
        ));
        let runtime = Arc::downgrade(&core);
        let driver = CoreTurnDriver::with_runtime(driver_config, core)
            .and_then(|driver| driver.with_media_root(&config.home.join("media")))
            .map_err(|error| LocalHostError::Setup(format!("session driver: {error}")))?;
        let mut host_config = HostConfig::new(host_state_dir);
        host_config.defer_empty_local_chat_runtime = embedded_phone;
        let host = match index {
            None => SessionHost::open(
                host_config,
                Arc::new(driver),
                stores.transcripts,
                stores.approvals,
            ),
            Some(index) => SessionHost::open_with_profile(
                host_config,
                Arc::new(driver),
                stores.transcripts,
                stores.approvals,
                harw_session_host::ToolHost::disabled(),
                harw_session_host::ProfileShare {
                    settings: harw_session_host::ShareSettings {
                        mode: harw_session_host::ShareMode::Continue,
                        tenant: harw_types::TenantId::from_str(LOCAL_TENANT),
                        legacy_rows: 100,
                        listener_tier: PermissionTier::Owner,
                    },
                    index,
                },
            ),
        }
        .map_err(|error| LocalHostError::Host(error.to_string()))?;
        if let Some(ops) = read_ops {
            let ops: Arc<dyn harw_session_host::OpsPort> = if desktop {
                Arc::new(operator_ops::OperatorOps::new(ops))
            } else {
                Arc::new(ops)
            };
            let ops: Arc<dyn harw_session_host::OpsPort> = match folder_ops {
                Some((admission, folders, opener)) => {
                    Arc::new(folder_ops::FolderOps::new(ops, admission, folders, opener))
                }
                None => ops,
            };
            host.install_ops(ops)
                .map_err(|error| LocalHostError::Host(error.to_string()))?;
        }
        let profile_dir =
            harw_home::profile_dir(&config.home, &harw_home::active_profile_name(&config.home))
                .map_err(|error| LocalHostError::Setup(error.to_string()))?;
        let library_layers = vec![config.home.clone(), profile_dir];
        let library: harw_session_host::overview::AgentLibrary =
            Arc::new(move || agent_library(&library_layers));
        host.install_overview(Arc::new(harw_session_host::overview::Overview::new(
            Some(agent_jobs),
            Some(library),
        )))
        .map_err(|error| LocalHostError::Host(error.to_string()))?;
        host.resume_handoffs();
        Ok(Self {
            host,
            owner: config.owner,
            state_dir: config.state_dir,
            core: runtime,
            remote_folders,
        })
    }

    /// Finds the hosted session a child agent works for, for example to run
    /// it on the model route of that chat. It keeps nothing of the host alive.
    #[must_use]
    pub fn agent_root_lookup(&self) -> AgentRootLookup {
        let core = Weak::clone(&self.core);
        Arc::new(move |agent: &SessionId| core.upgrade()?.root_of_agent(agent))
    }

    /// A connection with the owner's identity.
    ///
    /// # Errors
    /// [`LocalHostError::Host`] when the host refuses (e.g. draining).
    pub fn connect_owner(&self) -> Result<HostConnection, LocalHostError> {
        self.host
            .connect(self.owner.identity())
            .map_err(|error| LocalHostError::Host(error.to_string()))
    }

    /// The session host.
    #[must_use]
    pub fn host(&self) -> &SessionHost {
        &self.host
    }

    /// The owner the sessions belong to.
    #[must_use]
    pub fn owner(&self) -> &LocalOwner {
        &self.owner
    }

    /// The state directory.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Drains the host and ends the chosen remote folders; the durable state
    /// stays on disk.
    pub fn shutdown(&self) {
        self.host.drain(0);
        if let Some(folders) = &self.remote_folders {
            folders.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_authority::Permission;
    use harw_protocol::SessionPort;
    use harw_protocol::session_wire::{CreateParams, HelloParams, SESSION_WIRE_MINOR};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    /// The runtime tests' fixture UIA (`<home>/profiles/default`).
    fn write_fixture_uia(home: &Path) -> TestResult {
        let profile_dir = home.join("profiles").join("default");
        let agent_dir = profile_dir.join("agents").join("fixture-uia");
        std::fs::create_dir_all(&agent_dir)?;
        std::fs::write(
            agent_dir.join("definition.toml"),
            "schema = \"harwness.agent/v1\"\nid = \"harwness.agent.fixture-uia@1\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\n",
        )?;
        std::fs::write(
            profile_dir.join("config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n",
        )?;
        Ok(())
    }

    /// A phone-like config below `root` with the fixture UIA in its home.
    fn config_in(root: &Path) -> TestResult<LocalHostConfig> {
        let home = root.join("home");
        write_fixture_uia(&home)?;
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace)?;
        Ok(LocalHostConfig {
            home,
            workspace,
            state_dir: root.join("state"),
            owner: LocalOwner::new("phone:owner", PermissionTier::Owner),
            rights: HostRights::operator(),
        })
    }

    fn echo_model() -> Arc<dyn ModelProvider> {
        Arc::new(harw_core::EchoModelProvider::new("hi"))
    }

    fn wiring() -> SessionWiring {
        let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
        let (turn_tx, _turn_rx) = tokio::sync::mpsc::unbounded_channel();
        SessionWiring {
            event_tx,
            turn_tx,
            agent: None,
        }
    }

    fn permissions_of(built: &CoreSession) -> TestResult<Vec<Permission>> {
        let context = built
            .session
            .spawn_context()
            .ok_or("hosted session has a spawn context")?;
        Ok(context.sandbox.permissions().iter().collect())
    }

    #[test]
    fn a_session_without_spawn_context_fails_closed() -> TestResult {
        let (event_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = harw_core::AgentSession::new(
            harw_types::roles::AgentRole::Assistant,
            None,
            harw_extension_api::ExtensionRegistryBuilder::default().build(),
            event_tx,
        );
        let actor = ApprovalActor::Operator {
            id: "uid:1".to_owned(),
        };
        // No spawn context: binding must fail instead of silently keeping the
        // core's own actor (every approval would then hang).
        assert!(matches!(
            with_operator_actor(session, actor),
            Err(DriverBridgeError::Runtime(_))
        ));
        Ok(())
    }

    #[test]
    fn factory_binds_owner_actor_and_cuts_rights() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let built = config
            .core_factory(echo_model())
            .build(&SessionId::new(), None, wiring())?;
        let actor = built
            .session
            .spawn_context()
            .and_then(|context| context.approval_actor.clone());
        assert_eq!(
            actor,
            Some(ApprovalActor::Operator {
                id: "phone:owner".to_owned(),
            })
        );
        // Operator rights: read + write, no process execution, no network.
        let rights = permissions_of(&built)?;
        assert!(rights.contains(&Permission::WriteWorkspace));
        assert!(!rights.contains(&Permission::ExecuteProcess));
        assert!(!rights.contains(&Permission::NetworkAccess));
        Ok(())
    }

    #[test]
    fn a_job_ledger_and_a_chosen_agent_shape_the_session() -> TestResult {
        use harw_extension_api::AgentSpawner;
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let id = SessionId::new();
        let own_tool = harw_tools::ToolName::new("phone.only");
        let surface = ToolSurface {
            allow: vec![own_tool.as_str().to_owned()],
        };
        let orchestrator = || SessionWiring {
            agent: Some("coding-orchestrator".to_owned()),
            ..wiring()
        };
        let plain = config
            .core_factory(echo_model())
            .with_tool_surface(surface.clone())
            .build(&id, None, wiring())?;
        assert!(plain.session.registry().agent_job_submitter().is_none());
        assert!(plain.session.activation().is_tool_enabled(&own_tool));
        let unnarrowed = config
            .core_factory(echo_model())
            .build(&id, None, orchestrator())?;

        let chosen = config
            .core_factory(echo_model())
            .with_tool_surface(surface)
            .with_agent_job_store(Arc::new(JobStore::new(&config.state_dir)))
            .build(&id, None, orchestrator())?;
        assert!(chosen.session.registry().agent_job_submitter().is_some());
        let names = chosen
            .spawner
            .as_ref()
            .ok_or("hosted session has a spawner")?
            .delegation_targets(&id, false)
            .map_err(|_| "no delegation targets")?
            .names();
        assert!(names.iter().any(|name| name == "explorer"), "{names:?}");
        assert!(!names.iter().any(|name| name == "memory-steward"));
        // Its own tools, but the rights of the connection.
        assert_eq!(chosen.session.activation(), unnarrowed.session.activation());
        assert_eq!(permissions_of(&chosen)?, permissions_of(&plain)?);
        Ok(())
    }

    fn folder_factory(config: &LocalHostConfig) -> (LocalCoreFactory, RemoteFolders) {
        let folders = RemoteFolders::PerSession(Arc::default());
        let mut factory = config.core_factory(echo_model());
        factory.remote_folders = Some(folders.clone());
        (factory, folders)
    }

    /// The remote folder tools the first turn of `core` would see.
    fn folder_tools_of(core: &CoreSession) -> Vec<String> {
        let input = harw_extension_api::TurnStartInput {
            session_id: SessionId::new(),
            turn_id: harw_types::TurnId::new(),
        };
        for observer in core.session.registry().turn_observers() {
            observer.on_turn_start(&input);
        }
        listed_folder_tools(core)
    }

    fn listed_folder_tools(core: &CoreSession) -> Vec<String> {
        core.session
            .registry()
            .tool_providers()
            .iter()
            .flat_map(|provider| provider.tools())
            .map(|tool| tool.name().to_owned())
            .filter(|name| name.starts_with("remote_workspace."))
            .collect()
    }

    fn choose_folder(folders: &RemoteFolders, session: &SessionId) -> bool {
        folders
            .choice(session)
            .begin(harw_types::cancel::CancelToken::new())
            .finish(Ok(remote_folder::tests::FakeFolder::both()))
    }

    #[test]
    fn a_chosen_folder_belongs_to_one_session_and_needs_its_first_turn() -> TestResult {
        use remote_folder::{LIST_TOOL, READ_TOOL};
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let (factory, folders) = folder_factory(&config);
        let (id, other) = (SessionId::new(), SessionId::new());
        // The choice may be older than the core of its session.
        assert!(choose_folder(&folders, &id));
        let chosen = factory.build(&id, None, wiring())?;
        let without = factory.build(&other, None, wiring())?;
        assert!(listed_folder_tools(&chosen).is_empty());
        assert_eq!(folder_tools_of(&chosen), [READ_TOOL, LIST_TOOL]);
        assert!(folder_tools_of(&without).is_empty());
        folders.clear();
        assert!(listed_folder_tools(&chosen).is_empty());
        Ok(())
    }

    #[test]
    fn a_narrowed_surface_decides_about_the_remote_tools_too() -> TestResult {
        use remote_folder::{LIST_TOOL, READ_TOOL};
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let (factory, folders) = folder_factory(&config);
        let factory = factory.with_tool_surface(ToolSurface {
            allow: vec!["fs.read".to_owned()],
        });
        let id = SessionId::new();
        assert!(choose_folder(&folders, &id));
        let core = factory.build(&id, None, wiring())?;
        let local_list = harw_tools::ToolName::new("fs.list");
        let expected: &[&str] = if core.session.activation().is_tool_enabled(&local_list) {
            &[READ_TOOL, LIST_TOOL]
        } else {
            &[READ_TOOL]
        };
        assert_eq!(folder_tools_of(&core), expected);
        assert!(
            core.session
                .activation()
                .is_tool_enabled(&harw_tools::ToolName::new(READ_TOOL))
        );
        Ok(())
    }

    #[test]
    fn a_tool_that_always_asks_locally_is_not_offered_remotely() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        std::fs::write(
            config.home.join("profiles/default/config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n\n[policy]\nrequire_approval_for = [\"fs.read\"]\n",
        )?;
        let (factory, folders) = folder_factory(&config);
        let id = SessionId::new();
        assert!(choose_folder(&folders, &id));
        let core = factory.build(&id, None, wiring())?;
        assert_eq!(folder_tools_of(&core), [remote_folder::LIST_TOOL]);
        Ok(())
    }

    /// The ledger runs child agents only: a job tool of the session finds none.
    #[tokio::test]
    async fn the_child_ledger_is_no_service_of_the_session() -> TestResult {
        use harw_extension_api::{ToolCall, ToolExecutionContext, ToolName};
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let id = SessionId::new();
        let built = config
            .core_factory(echo_model())
            .with_agent_job_store(Arc::new(JobStore::new(&config.state_dir)))
            .build(&id, None, wiring())?;
        assert!(built.session.registry().agent_job_submitter().is_some());

        let spawn = built.session.spawn_context().ok_or("no spawn context")?;
        let context =
            ToolExecutionContext::new(id, harw_types::TurnId::new(), spawn.sandbox.clone());
        let call = ToolCall {
            id: harw_types::ToolCallId::new(),
            name: ToolName::new("cancel"),
            arguments: harw_tools::serde_json::json!({"work_id": "unknown"}),
        };
        let executor = built
            .session
            .registry()
            .tool_providers()
            .iter()
            .find_map(|provider| provider.executor(&call.name))
            .ok_or("a hosted session has the cancel tool")?;
        let Err(error) = executor.execute(&context, &call).await else {
            return Err("the session reached a job ledger".into());
        };
        let error = error.to_string();
        assert!(error.contains("job store is not configured"), "{error}");
        Ok(())
    }

    /// Passes the built cores on and keeps what a test admits children with.
    struct Observed {
        inner: LocalCoreFactory,
        built: std::sync::Mutex<Vec<Built>>,
    }

    #[derive(Clone)]
    struct Built {
        spawner: Arc<harw_core::ManagedAgentSpawner>,
        sandbox: harw_authority::SandboxSpec,
    }

    impl Observed {
        fn last(&self) -> TestResult<Built> {
            let built = self.built.lock().map_err(|_| "poisoned")?;
            Ok(built.last().ok_or("nothing was built")?.clone())
        }
    }

    impl CoreSessionFactory for Observed {
        fn archive_state_store(&self) -> Option<&dyn StateStore> {
            self.inner.archive_state_store()
        }

        fn build(
            &self,
            session_id: &SessionId,
            title: Option<&str>,
            wiring: SessionWiring,
        ) -> Result<CoreSession, DriverBridgeError> {
            let core = self.inner.build(session_id, title, wiring)?;
            if let (Some(spawner), Some(context), Ok(mut built)) = (
                core.spawner.as_ref(),
                core.session.spawn_context(),
                self.built.lock(),
            ) {
                built.push(Built {
                    spawner: Arc::clone(spawner),
                    sandbox: context.sandbox.clone(),
                });
            }
            Ok(core)
        }
    }

    impl Built {
        async fn admit(&self, role: &str, parent: &SessionId) -> TestResult<SessionId> {
            use harw_extension_api::{AgentSpawner, SpawnInput};
            let input = SpawnInput {
                parent_session_id: parent.clone(),
                handoff_call_id: harw_types::ToolCallId::new(),
                instructions: None,
                context: harw_tools::serde_json::json!({"task": "look around"}),
                ceiling: None,
            };
            Ok(self
                .spawner
                .spawn_child(role, input, self.sandbox.clone(), None)
                .await?)
        }
    }

    #[tokio::test]
    async fn child_agents_belong_to_their_chat_and_end_with_its_core() -> TestResult {
        use harw_session_driver::CoreRuntime;
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let factory = Arc::new(Observed {
            inner: config
                .core_factory(echo_model())
                .with_agent_job_store(Arc::new(JobStore::new(&config.state_dir))),
            built: std::sync::Mutex::default(),
        });
        let runtime = HarwCoreRuntime::new(Arc::clone(&factory) as _, &config.sessions_root());
        let root = SessionId::new();
        runtime.open_session(&root, None).await?;
        let first = factory.last()?;
        assert!(first.spawner.child_approvals_relayable());
        let orchestrator = first.admit("coding-orchestrator", &root).await?;
        let nested = first.admit("explorer", &orchestrator).await?;
        for agent in [&orchestrator, &nested] {
            assert_eq!(runtime.root_of_agent(agent), Some(root.clone()));
        }
        assert_eq!(runtime.root_of_agent(&SessionId::new()), None);

        // The choice waits until the agents have ended.
        assert!(runtime.has_running_agents(&root));
        let refused = refusal(runtime.select_agent(&root, Some("coding-orchestrator")))?;
        assert!(refused.contains("still running"), "{refused}");
        assert!(runtime.has_running_agents(&root));

        // Dropping the core stops the whole subtree.
        runtime.forget_session(&root)?;
        assert!(!first.spawner.child_approvals_relayable());
        assert!(
            first
                .spawner
                .list_descendants_for(&root)
                .iter()
                .all(|record| record.status.is_terminal())
        );
        assert_eq!(runtime.root_of_agent(&nested), None);
        // Their end will be recorded as part of the replacement.
        let store = &factory.inner.store;
        assert!(store.core_replaced(&orchestrator) && store.core_replaced(&nested));

        runtime.select_agent(&root, Some("coding-orchestrator"))?;
        runtime.open_session(&root, None).await?;
        let stopped = factory.last()?.admit("explorer", &root).await?;
        assert!(runtime.stop_all_agents(&root) >= 1);
        assert!(!runtime.has_running_agents(&root));
        // The user's stop is no replacement.
        runtime.forget_session(&root)?;
        assert!(!store.core_replaced(&stopped));
        Ok(())
    }

    /// What is recorded about a running agent keeps the core and the agent; a
    /// record of the same kind from another process does not count as own.
    #[tokio::test]
    async fn records_about_a_running_agent_are_the_chats_own_ones() -> TestResult {
        use harw_core::turn_loop::TurnInput;
        use harw_session_driver::CoreRuntime;
        use harw_session_host::driver::TurnDriver;
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let factory = Arc::new(Observed {
            inner: config
                .core_factory(echo_model())
                .with_agent_job_store(Arc::new(JobStore::new(&config.state_dir))),
            built: std::sync::Mutex::default(),
        });
        let sessions_root = config.sessions_root();
        let runtime = Arc::new(HarwCoreRuntime::new(
            Arc::clone(&factory) as _,
            &sessions_root,
        ));
        let driver = CoreTurnDriver::with_runtime(
            CoreDriverConfig::new(sessions_root),
            Arc::clone(&runtime) as Arc<dyn CoreRuntime>,
        )?;
        let root = SessionId::new();
        let (events, _received) = tokio::sync::mpsc::unbounded_channel();
        runtime
            .run_turn(&root, TurnInput::user("hello"), events)
            .await?;
        let store = &factory.inner.store;
        let settled = store
            .committed_fork_head(&root)?
            .ok_or("the turn wrote nothing")?;
        let own = || TurnDriver::own_head_since(&driver, &root, settled);

        let worker = factory.last()?.admit("explorer", &root).await?;
        // The admission is recorded by a task of its own.
        for _ in 0..500 {
            if own()?.is_some_and(|head| head > settled) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(own()?.is_some_and(|head| head > settled));
        assert!(TurnDriver::has_running_agents(&driver, &root));
        assert_eq!(runtime.root_of_agent(&worker), Some(root.clone()));

        let recorded = store.load_agent_orchestration(&root).await?;
        let event = recorded.last().ok_or("the admission was not recorded")?;
        let elsewhere = config.core_factory(echo_model());
        elsewhere
            .store
            .record_agent_orchestration(&root, event)
            .await?;
        assert_eq!(own()?, None);
        Ok(())
    }

    /// Counts the reports of waiting results.
    #[derive(Default)]
    struct Ready(std::sync::atomic::AtomicUsize);

    impl Ready {
        fn count(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl harw_session_host::driver::EventSink for Ready {
        fn emit(&self, event: harw_session_host::driver::DriverEvent) {
            if matches!(
                event,
                harw_session_host::driver::DriverEvent::BackgroundResultsReady
            ) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// The process ended between the end of the child and the next turn.
    #[tokio::test]
    async fn a_result_from_before_a_restart_is_delivered_exactly_once() -> TestResult {
        use harw_core::turn_loop::{TurnInput, TurnOutcome};
        use harw_session_driver::CoreRuntime;
        use harw_tools::serde_json::{from_value, json};
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let jobs = Arc::new(JobStore::new(&config.state_dir));
        // Every call is a new process with the same files.
        let started = || {
            let factory = Arc::new(Observed {
                inner: config
                    .core_factory(echo_model())
                    .with_agent_job_store(Arc::clone(&jobs)),
                built: std::sync::Mutex::default(),
            });
            let runtime = HarwCoreRuntime::new(Arc::clone(&factory) as _, &config.sessions_root());
            (factory, runtime)
        };
        let delivered = |root: &SessionId| -> TestResult<usize> {
            let mut count = 0;
            for record in TranscriptStore::new(&config.sessions_root()).reader(root)? {
                let payload = record?.payload;
                if payload.get("type").and_then(|kind| kind.as_str()) == Some("background_result") {
                    count += 1;
                }
            }
            Ok(count)
        };
        let root = SessionId::new();
        let (events, _received) = tokio::sync::mpsc::unbounded_channel();
        let (factory, runtime) = started();
        runtime
            .run_turn(&root, TurnInput::user("hello"), events.clone())
            .await?;
        let workspace = factory.last()?.sandbox.workspace().clone();
        drop((factory, runtime));

        let now = jiff::Timestamp::now().to_string();
        jobs.admit(&from_value(json!({
            "job": {
                "id": "work-1",
                "kind": {"custom": "agent"},
                "state": "completed",
                "budget": {"max_tokens": null, "max_wall": null, "max_tool_calls": null},
                "usage": {"tokens": 0, "wall": "PT0S", "tool_calls": 0},
                "retry": {
                    "max_attempts": 3,
                    "base_delay": "PT1S",
                    "factor": 2.0,
                    "max_delay": "PT10S"
                },
                "attempts": 0,
                "created_at": now,
                "updated_at": now
            },
            "scope": {
                "tenant": workspace.tenant().as_str(),
                "workspace": workspace.workspace().as_str(),
                "submitter": {"kind": "operator", "id": "phone:owner"}
            },
            "input": {
                "kind": "agent",
                "child_id": "child-1",
                "root_session_id": root.as_str(),
                "recovery": {"snapshot": {
                    "child": "child-1",
                    "parent": root.as_str(),
                    "role": "explorer",
                    "handoff_call_id": "call-1"
                }}
            },
            "submitted_at": now,
            "not_before": now,
            "lease": null,
            "lease_epoch": 1,
            "completion": {
                "completed_at": now,
                "outcome": {"kind": "succeeded", "detail": {"result": {"text": "found it"}}}
            },
            "cancellation": null,
            "revision": 1
        }))?)?;

        // The shared factory answers the search of a starting host.
        let shared = config
            .core_factory(echo_model())
            .with_agent_job_store(Arc::clone(&jobs));
        let search = HarwCoreRuntime::new(Arc::new(shared), &config.sessions_root());
        assert_eq!(search.sessions_with_handoffs().await?, [root.clone()]);

        let (_factory, runtime) = started();
        let sink = Arc::new(Ready::default());
        runtime
            .watch_handoffs(&root, Arc::clone(&sink) as _)
            .await?;
        for _ in 0..500 {
            if sink.count() > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(sink.count(), 1);
        assert!(runtime.has_background_results(&root));
        for _ in 0..2 {
            let input = TurnInput {
                background_only: true,
                ..TurnInput::default()
            };
            let outcome = runtime.run_turn(&root, input, events.clone()).await?;
            assert!(matches!(outcome, TurnOutcome::Completed));
            assert!(!runtime.has_background_results(&root));
            assert_eq!(delivered(&root)?, 1);
        }
        drop(runtime);

        assert!(search.sessions_with_handoffs().await?.is_empty());
        let (_factory, runtime) = started();
        let sink = Arc::new(Ready::default());
        runtime
            .watch_handoffs(&root, Arc::clone(&sink) as _)
            .await?;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(sink.count(), 0);
        assert!(!runtime.has_background_results(&root));
        assert_eq!(delivered(&root)?, 1);
        Ok(())
    }

    /// Also the proof that opening needs no Tokio runtime.
    #[test]
    fn the_root_lookup_knows_only_child_agents() -> TestResult {
        let temp = tempfile::tempdir()?;
        let host = LocalHost::open(config_in(temp.path())?, echo_model())?;
        let lookup = host.agent_root_lookup();
        assert!(host.core.upgrade().is_some());
        assert_eq!(lookup(&SessionId::new()), None);
        host.shutdown();
        Ok(())
    }

    /// The text a session was refused with ([`CoreSession`] has no `Debug`).
    fn refusal<T>(result: Result<T, DriverBridgeError>) -> TestResult<String> {
        match result {
            Err(DriverBridgeError::Runtime(text)) => Ok(text),
            Err(other) => Err(other.into()),
            Ok(_) => Err("the session was not refused".into()),
        }
    }

    #[test]
    fn session_workdir_refuses_instead_of_substituting_the_default() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("sessions");
        let default = temp.path().join("workspace");
        let project = temp.path().join("demo");
        let gone = temp.path().join("gone");
        std::fs::create_dir(&default)?;
        std::fs::create_dir(&project)?;
        let named = |name: &str, folder: Option<&Path>| -> TestResult<SessionId> {
            let id = SessionId::from_str(name);
            meta::set_project(&root, &id, folder, folder, Some("demo"))?;
            Ok(id)
        };

        // Old sessions without metadata and sessions that never named a folder.
        let old = SessionId::from_str("old");
        assert_eq!(session_workdir(&root, &old, None, &default)?, default);
        let unnamed = SessionId::from_str("unnamed");
        meta::set_project(&root, &unnamed, None, None, None)?;
        assert_eq!(session_workdir(&root, &unnamed, None, &default)?, default);

        let in_default = named("in-default", Some(&default))?;
        assert_eq!(
            session_workdir(&root, &in_default, None, &default)?,
            default
        );
        let deleted = named("deleted", Some(&gone))?;
        assert_eq!(
            refusal(session_workdir(&root, &deleted, None, &default))?,
            FOLDER_MISSING
        );
        let outside = named("outside", Some(&project))?;
        assert_eq!(
            refusal(session_workdir(&root, &outside, None, &default))?,
            FOLDER_UNAVAILABLE
        );
        let no_folder = named("no-folder", None)?;
        assert_eq!(
            refusal(session_workdir(&root, &no_folder, None, &default))?,
            FOLDER_UNKNOWN
        );
        let broken = named("broken", Some(&project))?;
        let sidecar = meta::meta_path(&root, &broken);
        std::fs::write(&sidecar, b"{ not json")?;
        assert_eq!(
            refusal(session_workdir(&root, &broken, None, &default))?,
            FOLDER_UNKNOWN
        );
        assert_eq!(std::fs::read(&sidecar)?, b"{ not json");

        // The resolver's folder wins, but only while it exists.
        assert_eq!(
            session_workdir(&root, &outside, Some(project.clone()), &default)?,
            project
        );
        assert_eq!(
            refusal(session_workdir(&root, &outside, Some(gone), &default))?,
            FOLDER_MISSING
        );
        Ok(())
    }

    #[test]
    fn session_workdir_refuses_a_bound_session_without_a_folder() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("sessions");
        let default = temp.path().join("workspace");
        std::fs::create_dir(&default)?;
        let part = harw_session_store::PartId::parse(&"a".repeat(64))?;
        let bound = SessionId::from_str("bound");
        harw_session_store::bind_session(&root, &bound, &part)?;
        assert_eq!(
            refusal(session_workdir(&root, &bound, None, &default))?,
            FOLDER_BOUND
        );
        // Naming the default workspace does not help either.
        meta::set_project(&root, &bound, Some(&default), Some(&default), None)?;
        assert_eq!(
            refusal(session_workdir(&root, &bound, None, &default))?,
            FOLDER_BOUND
        );
        let ordinary = SessionId::from_str("ordinary");
        assert_eq!(session_workdir(&root, &ordinary, None, &default)?, default);

        std::fs::write(root.join(".isolated/routes/bound.route.json"), b"{")?;
        assert_eq!(
            refusal(session_workdir(&root, &bound, None, &default))?,
            FOLDER_UNKNOWN
        );
        Ok(())
    }

    /// [`config_in`] with a scaffolded home whose profile keeps its sessions in
    /// the store of the host.
    fn config_with_own_store(root: &Path) -> TestResult<LocalHostConfig> {
        let config = config_in(root)?;
        harw_home::ensure_home(&config.home)?;
        std::fs::write(
            config.home.join("profiles/default/config.toml"),
            format!(
                "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n\n[session]\nstore_dir = {:?}\n",
                config.sessions_root()
            ),
        )?;
        Ok(config)
    }

    /// `<tempdir>/user`, canonical: the search for a project ends in the tempdir.
    fn user_dir(temp: &tempfile::TempDir) -> TestResult<PathBuf> {
        Ok(std::fs::canonicalize(temp.path())?.join("user"))
    }

    fn garden() -> harw_protocol::project_memory::ProjectCreateParams {
        harw_protocol::project_memory::ProjectCreateParams {
            request_id: "create-garden".into(),
            name: "Garden".into(),
            memory: harw_protocol::project_memory::ProjectMemoryChoice::Isolated,
            read_general: false,
            read_projects: false,
            released: false,
            instance_id: None,
            confirmation: None,
        }
    }

    #[test]
    fn factory_refuses_an_isolated_project_with_a_session_store_of_its_own() -> TestResult {
        use harw_protocol::project_memory::ProjectCreateResult;
        use harw_session_host::index::{ProfileIndex as _, ProjectMemoryOutcome};

        let temp = tempfile::tempdir()?;
        let root = user_dir(&temp)?;
        let config = config_with_own_store(&root)?;
        let sessions_root = config.sessions_root();
        std::fs::create_dir_all(&sessions_root)?;
        let projects = root.join("projects");
        let index = FolderProfileIndex::new(sessions_root, projects.clone())
            .with_project_memory(&config.home);
        let created =
            index
                .project_memory()
                .ok_or("no project memory")?
                .create(&garden(), false, &|| Ok(()))?;
        assert!(matches!(
            created,
            ProjectMemoryOutcome::Done(ProjectCreateResult::Created { .. })
        ));
        let folder = projects.join("garden");
        let factory = config
            .core_factory(echo_model())
            .with_session_cwd(Arc::new(move |_: &SessionId| Some(folder.clone())));
        factory.build(&SessionId::new(), None, wiring())?;

        // The profile keeps its sessions in its own folder again.
        write_fixture_uia(&config.home)?;
        assert_eq!(
            refusal(factory.build(&SessionId::new(), None, wiring()))?,
            FOREIGN_SESSION_STORE
        );
        // An ordinary folder does not care where its sessions lie.
        config
            .core_factory(echo_model())
            .build(&SessionId::new(), None, wiring())?;
        Ok(())
    }

    #[test]
    fn factory_never_moves_a_project_session_to_the_default_workspace() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let sessions_root = config.sessions_root();
        let projects = temp.path().join("projects");
        let demo = projects.join("demo");
        std::fs::create_dir_all(&demo)?;
        let index = FolderProfileIndex::new(sessions_root.clone(), projects);
        let resolver: SessionCwdResolver = Arc::new(move |id: &SessionId| {
            harw_session_host::ProfileIndex::workdir(&index, id)
                .ok()
                .flatten()
        });
        let factory = config.core_factory(echo_model()).with_session_cwd(resolver);
        let workspace_of = |id: &SessionId| -> TestResult<PathBuf> {
            let built = factory.build(id, None, wiring())?;
            let context = built
                .session
                .spawn_context()
                .ok_or("hosted session has a spawn context")?;
            Ok(context.sandbox.workspace().canonical_root().to_path_buf())
        };

        let assigned = SessionId::new();
        meta::set_project(
            &sessions_root,
            &assigned,
            Some(&demo),
            Some(&demo),
            Some("demo"),
        )?;
        assert_eq!(workspace_of(&assigned)?, std::fs::canonicalize(&demo)?);
        std::fs::remove_dir_all(&demo)?;
        assert_eq!(
            refusal(factory.build(&assigned, None, wiring()))?,
            FOLDER_MISSING
        );

        assert_eq!(
            workspace_of(&SessionId::new())?,
            std::fs::canonicalize(&config.workspace)?
        );

        let broken = SessionId::new();
        std::fs::write(meta::meta_path(&sessions_root, &broken), b"{ not json")?;
        assert_eq!(
            refusal(factory.build(&broken, None, wiring()))?,
            FOLDER_UNKNOWN
        );
        Ok(())
    }

    #[test]
    fn with_tier_observer_is_read_only() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let built = config
            .core_factory(echo_model())
            .with_tier(PermissionTier::Observer)
            .build(&SessionId::new(), None, wiring())?;
        assert_eq!(permissions_of(&built)?, vec![Permission::ReadWorkspace]);
        Ok(())
    }

    #[test]
    fn owner_identity_is_local_without_tool_or_gateway_caps() -> TestResult {
        let owner = LocalOwner::new("phone:owner", PermissionTier::Owner);
        let identity = owner.identity();
        identity.validate()?;
        assert!(matches!(identity.zone, TrustZone::Local));
        assert!(!identity.caps.tool_call);
        assert_eq!(identity.caps, caps_for_tier(PermissionTier::Owner));
        assert_eq!(identity.actor, owner.actor());
        assert_eq!(identity.label, "local-phone:owner");
        assert!(identity.tenant.is_none());
        assert_eq!(LocalOwner::for_uid(7, PermissionTier::Operator).id, "uid:7");
        Ok(())
    }

    #[test]
    fn runtime_spec_has_no_overrides() -> TestResult {
        let owner = LocalOwner::new("phone:owner", PermissionTier::Owner);
        let principal = owner.principal(IngressSurface::Tui);
        let spec = runtime_spec(
            EntryKind::SessionHost,
            Path::new("/h"),
            Path::new("/w"),
            principal.clone(),
        );
        assert_eq!(spec.entry, EntryKind::SessionHost);
        assert_eq!(spec.home, Path::new("/h"));
        assert_eq!(spec.cwd, Path::new("/w"));
        assert_eq!(spec.principal, principal);
        assert!(spec.mode_override.is_none());
        assert!(spec.active_agent.is_none());
        assert!(spec.reasoning_effort.is_none());
        assert!(spec.approval_override.is_none());
        assert!(spec.model_override.is_none());
        assert!(spec.embedded.is_none());
        assert!(spec.child_backend.is_none());
        Ok(())
    }

    fn hello() -> HelloParams {
        HelloParams {
            client_label: "test".into(),
            wire_minor: SESSION_WIRE_MINOR,
            features: vec![],
            requested_caps: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fork_copies_the_durable_prefix_while_the_same_source_model_is_blocked() -> TestResult {
        use harw_protocol::session_wire::{AttachParams, ForkFrom, SubmitParams, SubmitResult};
        use harw_protocol::{HostedState, SessionEvent, SessionFrame, StreamProfile};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        struct BlockingSecondRequest {
            calls: AtomicUsize,
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        impl ModelProvider for BlockingSecondRequest {
            fn respond<'a>(
                &'a self,
                request: harw_core::ModelRequest,
            ) -> harw_core::ModelFuture<'a> {
                use harw_protocol::items::{ContentPart, TurnItem};
                Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    if request.history.items().iter().any(|item| {
                        matches!(item, TurnItem::UserMessage(user) if user.content.iter().any(|part| {
                            matches!(part, ContentPart::Text { text } if text == "new running user")
                        }))
                    }) {
                        self.entered.notify_one();
                        self.release.notified().await;
                    }
                    Ok(harw_core::ModelResponse::text("durable answer"))
                })
            }
        }

        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let transcript_store = TranscriptStore::new(&config.sessions_root());
        let model = Arc::new(BlockingSecondRequest {
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let host = LocalHost::open_with_projects(
            config,
            model.clone(),
            Vec::new(),
            Some(ToolSurface { allow: Vec::new() }),
            Some(temp.path().join("projects")),
        )?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        let source = port.create(CreateParams::default()).await?.session_id;
        let submit = |text: &str, head| SubmitParams {
            files: Vec::new(),
            session_id: source.clone(),
            text: text.to_owned(),
            expect_head: head,
            client_msg_id: text.to_owned(),
            force: false,
            images: Vec::new(),
            rewind_before: None,
        };
        let items = |id: &SessionId| -> TestResult<Vec<harw_session_store::TranscriptRecord>> {
            let mut items = Vec::new();
            for record in transcript_store.reader(id)? {
                let record = record?;
                if record.kind == harw_session_store::RecordKind::Item {
                    items.push(record);
                }
            }
            Ok(items)
        };
        let attach = || AttachParams {
            session_id: source.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: 200,
        };
        let (initial, mut startup) = port.attach(attach()).await?;
        assert!(matches!(
            port.submit(submit("first user", initial.head)).await?,
            SubmitResult::Accepted { .. }
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            // The settled head follows the terminal event; an earlier attach
            // would submit against an outdated one.
            let mut completed = false;
            while let Some(frame) = startup.next().await? {
                match frame.frame {
                    SessionFrame::Session(SessionEvent::SessionError { message, .. }) => {
                        return Err::<(), Box<dyn std::error::Error + Send + Sync>>(message.into());
                    }
                    SessionFrame::Turn(harw_protocol::TurnEvent::TurnCompleted { .. }) => {
                        completed = true;
                    }
                    SessionFrame::Heartbeat if completed => return Ok(()),
                    _ => {}
                }
            }
            Err("source attachment ended".into())
        })
        .await??;
        let (before, _) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if port
                    .list()
                    .await?
                    .iter()
                    .any(|row| row.session_id == source && row.state == HostedState::Idle)
                    && model.calls.load(Ordering::SeqCst) != 0
                {
                    return port
                        .attach(AttachParams {
                            session_id: source.clone(),
                            from: None,
                            profile: StreamProfile::Full,
                            tail_items: 200,
                        })
                        .await;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            format!(
                "first turn did not settle: model calls = {}",
                model.calls.load(Ordering::SeqCst)
            )
        })??;
        assert!(matches!(
            port.submit(submit("new running user", before.head)).await?,
            SubmitResult::Accepted { .. }
        ));
        tokio::time::timeout(Duration::from_secs(10), model.entered.notified())
            .await
            .map_err(|_| "second user turn never reached the provider")?;
        let model_calls = model.calls.load(Ordering::SeqCst);
        let running = items(&source)?;
        let target = running
            .iter()
            .rev()
            .find(|item| item.payload["type"] == "user_message")
            .and_then(|item| item.payload["id"].as_str())
            .ok_or("running user was not persisted before model")?
            .to_owned();
        assert!(
            harw_session_store::head(&transcript_store, &source)?.next_sequence
                > before.head.durable
        );
        let control_started = std::time::Instant::now();
        // This factory starts a full local runtime for each fresh session.
        // Prove the same host can create an ordinary sibling while inference
        // is paused, then give fork only a bounded additional setup margin.
        tokio::time::timeout(
            Duration::from_secs(10),
            port.create(CreateParams::default()),
        )
        .await
        .map_err(|_| "ordinary fresh-session control timed out")??;
        let control_elapsed = control_started.elapsed();
        let result = tokio::time::timeout(
            control_elapsed.saturating_add(Duration::from_secs(2)),
            port.create(CreateParams {
                fork_from: Some(ForkFrom {
                    session_id: source.clone(),
                    before_item: target,
                    displayed: None,
                }),
                ..CreateParams::default()
            }),
        )
        .await;
        model.release.notify_one();
        let fork = result.map_err(|_| "fork waited for the source model")??;
        assert_ne!(fork.session_id, source);
        let seeded = items(&fork.session_id)?;
        assert_eq!(seeded.len(), 2);
        assert_eq!(seeded[0].payload["type"], "user_message");
        assert_eq!(seeded[1].payload["type"], "assistant_message");
        assert_ne!(seeded[0].recorded_at, running[0].recorded_at);
        assert!(
            seeded
                .iter()
                .zip(&running)
                .all(|(new, old)| new.payload == old.payload)
        );
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            model_calls,
            "fork never invoked a model"
        );
        host.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn archive_import_adapter_uses_the_actual_local_writer_without_opening_a_session()
    -> TestResult {
        use harw_session_host::driver::TurnDriver as _;
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let factory = Arc::new(config.core_factory(echo_model()));
        let driver = CoreTurnDriver::with_factory(
            CoreDriverConfig::new(config.sessions_root()),
            factory.clone(),
        )?;
        let session = SessionId::new();
        let binding = driver.archive_journal_binding(&session)?;
        assert_eq!(binding.root, config.sessions_root());
        assert_eq!(binding.thread, hosted_thread(&session));
        assert_eq!(driver.archive_published_head(&session)?, None);
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("offline fixture");
        factory
            .archive_state_store()
            .ok_or("factory omitted its writer")?
            .save_history(&session, &history)
            .await?;
        assert_eq!(
            driver
                .archive_published_head(&session)?
                .map(std::num::NonZeroU64::get),
            Some(3)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_files_reach_the_model_as_bounded_user_data_and_survive_restart() -> TestResult
    {
        use harw_protocol::session_wire::{
            AttachParams, FileBeginParams, FileChunkParams, FileFinishParams, FileReadParams,
            SubmitImage, SubmitParams, SubmitResult, features,
        };
        use harw_protocol::{SessionEvent, SessionFrame, StreamProfile, TurnEvent};
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;
        use tokio::sync::Notify;

        struct GatedAssembly {
            entered: Notify,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl AssemblyContributor for GatedAssembly {
            fn contribute(
                &self,
                _: &ext::AssemblyInputs<'_>,
                _: &mut ext::AssemblyParts,
            ) -> ext::RuntimeResult<()> {
                self.entered.notify_one();
                let release = self
                    .release
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(release) = release {
                    // The sender is dropped on either success or test failure.
                    let _ = release.recv();
                }
                Ok(())
            }
        }

        #[derive(Default)]
        struct Capture(std::sync::Mutex<Vec<harw_core::ModelMessage>>);
        impl ModelProvider for Capture {
            fn respond<'a>(
                &'a self,
                request: harw_core::ModelRequest,
            ) -> harw_core::ModelFuture<'a> {
                Box::pin(async move {
                    *self.0.lock().expect("capture request") = request.history.to_model_messages();
                    Ok(harw_core::ModelResponse::text("done"))
                })
            }
        }
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let model = Arc::new(Capture::default());
        let (release, blocker) = mpsc::channel();
        let assembly = Arc::new(GatedAssembly {
            entered: Notify::new(),
            release: Mutex::new(Some(blocker)),
        });
        let host = LocalHost::open_phone_with_projects(
            config.clone(),
            model.clone(),
            vec![assembly.clone()],
            Some(ToolSurface::default()),
            Some(temp.path().join("projects")),
        )?;
        let port = host.connect_owner()?;
        let hello = HelloParams {
            features: vec![features::SESSION_FILES_V1.into()],
            ..hello()
        };
        assert!(
            port.hello(hello.clone())
                .await?
                .features
                .contains(&features::SESSION_FILES_V1.to_owned())
        );
        // Keep the assembly gate closed through both acknowledgements. The
        // host may still yield while persisting the new session and attachments.
        let id = tokio::time::timeout(
            Duration::from_secs(15),
            port.create(CreateParams::default()),
        )
        .await
        .map_err(|_| "creating an empty chat waited for the blocked runtime")??
        .session_id;
        assert!(
            port.list()
                .await?
                .iter()
                .any(|session| session.session_id == id)
        );
        let attach = AttachParams {
            session_id: id.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: 200,
        };
        let (ack, mut frames) = port.attach(attach.clone()).await?;
        // The 4-byte UTF-8 scalar starts one byte before the excerpt limit.
        let samples = [
            (
                "notes.txt",
                4099,
                "c472ef6d81c2aec586cc97894641d46a81bf0672b65f0231e1ba9b7152645a1b",
                "YWJj".repeat(1365) + "8J+SoQ==",
            ),
            (
                "app.apk",
                18,
                "259e360a7265fddd009c7d38cef5525ee72c93a60caa3d3917c7ea5d7c642ed5",
                "UEsDBGJpbmFyeS1zZWNyZXQA".into(),
            ),
            (
                "invalid.txt",
                19,
                "cd084d29cd958f4d27458166f622f15faa01fe747e990df2c02ba0b407ecc34b",
                "dW5kZWNvZGFibGUtc2VjcmV0/w==".into(),
            ),
        ];
        let mut refs = Vec::new();
        for (name, size_bytes, digest, data) in &samples {
            let start = port
                .file_begin(FileBeginParams {
                    session_id: id.clone(),
                    name: name.to_string(),
                    mime: "application/octet-stream".into(),
                    size_bytes: *size_bytes,
                    sha256: digest.to_string(),
                })
                .await?;
            port.file_chunk(FileChunkParams {
                session_id: id.clone(),
                file_id: start.file_id.clone(),
                offset: 0,
                data_b64: data.clone(),
            })
            .await?;
            refs.push(
                port.file_finish(FileFinishParams {
                    session_id: id.clone(),
                    file_id: start.file_id,
                })
                .await?,
            );
        }
        let submit = port.submit(SubmitParams {
            session_id: id.clone(),
            text: "Read the attached notes".into(),
            expect_head: ack.head,
            client_msg_id: "first-phone-turn".into(),
            files: refs.iter().map(|f| f.file_id.clone()).collect(),
            images: vec![SubmitImage::inline(
                "image/png",
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg==",
            )],
            force: false,
            rewind_before: None,
        });
        let receipt = tokio::time::timeout(Duration::from_secs(15), submit)
            .await
            .map_err(|_| "first submit waited for the blocked runtime")??;
        assert!(matches!(receipt, SubmitResult::Accepted { .. }));
        tokio::time::timeout(Duration::from_secs(15), assembly.entered.notified()).await?;
        assert!(model.0.lock().map_err(|_| "capture poisoned")?.is_empty());
        release.send(())?;

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut saw_reply = false;
            while let Some(frame) = frames.next().await? {
                match frame.frame {
                    SessionFrame::Session(SessionEvent::SessionError { message, .. }) => {
                        return Err::<(), Box<dyn std::error::Error + Send + Sync>>(message.into());
                    }
                    SessionFrame::Turn(TurnEvent::ItemAdded {
                        item: harw_protocol::TurnItem::AssistantMessage(message),
                        ..
                    }) => {
                        saw_reply |= message.content.iter().any(|part| matches!(
                            part, harw_protocol::items::ContentPart::Text { text } if text == "done"
                        ));
                    }
                    SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                        return if saw_reply {
                            Ok(())
                        } else {
                            Err("missing first reply".into())
                        };
                    }
                    _ => {}
                }
            }
            Err("no completed file turn".into())
        })
        .await??;
        {
            let messages = model.0.lock().map_err(|_| "capture poisoned")?;
            let (user, images) = messages
                .iter()
                .find_map(|m| match m {
                    harw_core::ModelMessage::User { text, images }
                        if text.contains("notes.txt") =>
                    {
                        Some((text, images))
                    }
                    _ => None,
                })
                .ok_or("model did not receive user file data")?;
            assert!(user.contains("Read the attached notes"));
            assert_eq!(images.len(), 1);
            assert!(images[0].bytes().is_some());
            assert!(user.contains(&"abc".repeat(1365)));
            assert!(user.contains("\"truncated\":true"));
            assert!(!user.contains('💡') && !user.contains('�'));
            assert!(user.contains("app.apk") && user.contains("invalid.txt"));
            assert!(!user.contains("binary-secret") && !user.contains("undecodable-secret"));
            assert!(!user.contains(&samples[1].3));
        }
        drop(frames);
        drop(port);
        host.shutdown();
        drop(host);

        let host = LocalHost::open(config, echo_model())?;
        let port = host.connect_owner()?;
        port.hello(hello).await?;
        let (_, mut history) = port.attach(attach).await?;
        let message = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(frame) = history.next().await? {
                if let SessionFrame::Turn(TurnEvent::ItemAdded {
                    item: harw_protocol::TurnItem::UserMessage(message),
                    ..
                }) = frame.frame
                {
                    return Ok::<_, harw_protocol::PortError>(message);
                }
            }
            Err(harw_protocol::PortError::NotFound)
        })
        .await??;
        assert_eq!(message.files, refs);
        for (index, sample) in samples.iter().enumerate() {
            let original = port
                .file_read(FileReadParams {
                    session_id: id.clone(),
                    item_id: message.id.clone(),
                    attachment_index: index as u32,
                    offset: 0,
                })
                .await?;
            assert_eq!(original.file, refs[index]);
            assert_eq!(original.data_b64, sample.3);
        }
        host.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn phone_reports_a_cold_runtime_error_on_the_first_turn() -> TestResult {
        use harw_protocol::session_wire::{AttachParams, SubmitParams, SubmitResult};
        use harw_protocol::{HostedState, SessionEvent, SessionFrame, StreamProfile};
        use std::time::Duration;

        struct UnavailableAssembly;

        impl AssemblyContributor for UnavailableAssembly {
            fn contribute(
                &self,
                _: &ext::AssemblyInputs<'_>,
                _: &mut ext::AssemblyParts,
            ) -> ext::RuntimeResult<()> {
                Err(harw_runtime::RuntimeError::Config {
                    detail: "fixture runtime unavailable".into(),
                })
            }
        }

        let temp = tempfile::tempdir()?;
        let host = LocalHost::open_phone_with_projects(
            config_in(temp.path())?,
            echo_model(),
            vec![Arc::new(UnavailableAssembly)],
            Some(ToolSurface::default()),
            None,
        )?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        let id = port.create(CreateParams::default()).await?.session_id;
        let (ack, mut frames) = port
            .attach(AttachParams {
                session_id: id.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 10,
            })
            .await?;
        assert!(matches!(
            port.submit(SubmitParams {
                session_id: id.clone(),
                text: "first prompt".into(),
                expect_head: ack.head,
                client_msg_id: "first".into(),
                files: vec![],
                images: vec![],
                force: false,
                rewind_before: None,
            })
            .await?,
            SubmitResult::Accepted { .. }
        ));

        let reason = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(frame) = frames.next().await? {
                if let SessionFrame::Session(SessionEvent::SessionError {
                    message,
                    retryable,
                    ..
                }) = frame.frame
                {
                    assert!(retryable);
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(message);
                }
            }
            Err("missing first-turn failure".into())
        })
        .await??;
        assert!(reason.contains("fixture runtime unavailable"));
        assert!(
            port.list()
                .await?
                .iter()
                .any(|session| session.session_id == id && session.state == HostedState::Idle)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn phone_read_commands_never_fall_back_to_the_default_workspace() -> TestResult {
        use harw_protocol::PortError;
        use harw_protocol::session_wire::{CommandRunParams, features};

        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let sessions_root = config.sessions_root();
        let projects = temp.path().join("projects");
        let demo = projects.join("demo");
        std::fs::create_dir_all(&demo)?;
        let host = LocalHost::open_phone_with_projects(
            config,
            echo_model(),
            Vec::new(),
            Some(ToolSurface::default()),
            Some(projects),
        )?;
        let port = host.connect_owner()?;
        port.hello(HelloParams {
            features: vec![features::MANAGE.to_owned()],
            ..hello()
        })
        .await?;
        let unnamed = port.create(CreateParams::default()).await?.session_id;
        let id = port.create(CreateParams::default()).await?.session_id;
        meta::set_project(&sessions_root, &id, Some(&demo), Some(&demo), Some("demo"))?;
        let show = |id: &SessionId| {
            port.command_run(CommandRunParams {
                session_id: Some(id.clone()),
                line: "/models show".into(),
                client_msg_id: "read".into(),
            })
        };

        show(&unnamed).await?;
        show(&id).await?;
        std::fs::remove_dir_all(&demo)?;
        match show(&id).await {
            Err(PortError::Denied(reason)) => assert_eq!(reason, FOLDER_MISSING),
            other => return Err(format!("expected a refusal, got {other:?}").into()),
        }
        show(&unnamed).await?;
        host.shutdown();
        Ok(())
    }

    /// Files below `root` that contain `text`.
    fn files_with(root: &Path, text: &str) -> TestResult<Vec<PathBuf>> {
        let mut found = Vec::new();
        let mut open = vec![root.to_path_buf()];
        while let Some(directory) = open.pop() {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let (kind, path) = (entry.file_type()?, entry.path());
                if kind.is_dir() {
                    open.push(path);
                } else if kind.is_file()
                    && String::from_utf8_lossy(&std::fs::read(&path)?).contains(text)
                {
                    found.push(path);
                }
            }
        }
        Ok(found)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chats_of_an_isolated_project_stay_in_its_part() -> TestResult {
        use harw_protocol::project_memory::ProjectCreateResult;
        use harw_protocol::session_wire::{CreateInParams, features};

        let temp = tempfile::tempdir()?;
        let root = user_dir(&temp)?;
        let config = config_with_own_store(&root)?;
        let (home, sessions_root) = (config.home.clone(), config.sessions_root());
        let host = LocalHost::open_with_projects(
            config,
            echo_model(),
            Vec::new(),
            None,
            Some(root.join("projects")),
        )?;
        let port = host.connect_owner()?;
        let ack = port
            .hello(HelloParams {
                features: vec![features::PROJECT_MEMORY_V1.to_owned()],
                ..hello()
            })
            .await?;
        assert!(harw_protocol::project_memory::negotiated(&ack));

        let ProjectCreateResult::Created { memory, .. } = port.project_create(garden()).await?
        else {
            return Err("the project was not created".into());
        };
        let id = port
            .create_in(CreateInParams {
                project_key: memory.project_key.clone(),
                title: None,
            })
            .await?
            .session_id;
        let secret = "the secret seed of the garden";
        let (_, frames) = settled_turn(&port, &id, secret).await?;
        drop(frames);

        let part = memory.part_id.as_ref().ok_or("part id missing")?;
        let own = sessions_root.join(".isolated").join(part.as_str());
        let kept = files_with(&sessions_root, secret)?;
        assert!(!kept.is_empty());
        assert!(kept.iter().all(|path| path.starts_with(&own)), "{kept:?}");
        // Nothing of it reaches the ordinary memory of the profile.
        let parts = harw_home::project_parts_dir(&home.join("profiles/default"));
        let learned = files_with(&home, secret)?;
        assert!(
            learned.iter().all(|path| path.starts_with(&parts)),
            "{learned:?}"
        );

        // A client that did not ask for the feature never learns of the chat.
        let older = host.connect_owner()?;
        older.hello(hello()).await?;
        assert!(older.list().await?.iter().all(|row| row.session_id != id));
        host.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_with_a_store_of_its_own_offers_no_project_memory() -> TestResult {
        use harw_protocol::session_wire::features;

        let temp = tempfile::tempdir()?;
        let root = user_dir(&temp)?;
        let host = LocalHost::open_with_projects(
            config_in(&root)?,
            echo_model(),
            Vec::new(),
            None,
            Some(root.join("projects")),
        )?;
        let port = host.connect_owner()?;
        let ack = port
            .hello(HelloParams {
                features: vec![features::PROJECT_MEMORY_V1.to_owned()],
                ..hello()
            })
            .await?;
        assert!(!harw_protocol::project_memory::negotiated(&ack));
        assert!(port.project_create(garden()).await.is_err());
        host.shutdown();
        Ok(())
    }

    /// Item ID, role and text of a visible message.
    type Message = (
        String,
        harw_protocol::session_wire::DisplayedForkRoleV1,
        String,
    );

    /// Runs one turn to its settled end. The returned stream keeps the session
    /// attached, which a displayed fork requires.
    async fn settled_turn(
        port: &HostConnection,
        id: &SessionId,
        text: &str,
    ) -> TestResult<(harw_protocol::Cursor, Box<dyn harw_protocol::FrameSource>)> {
        use harw_protocol::session_wire::{AttachParams, SubmitParams, SubmitResult};
        use harw_protocol::{HostedState, SessionEvent, SessionFrame, StreamProfile, TurnEvent};
        use std::time::Duration;

        let attach = AttachParams {
            session_id: id.clone(),
            from: None,
            profile: StreamProfile::Full,
            tail_items: 200,
        };
        let (ack, mut frames) = port.attach(attach.clone()).await?;
        let submitted = port
            .submit(SubmitParams {
                session_id: id.clone(),
                text: text.to_owned(),
                expect_head: ack.head,
                client_msg_id: text.to_owned(),
                force: false,
                images: Vec::new(),
                files: Vec::new(),
                rewind_before: None,
            })
            .await?;
        assert!(matches!(submitted, SubmitResult::Accepted { .. }));
        tokio::time::timeout(Duration::from_secs(15), async {
            // The settled head follows the terminal event.
            let mut completed = false;
            while let Some(frame) = frames.next().await? {
                match frame.frame {
                    SessionFrame::Session(SessionEvent::SessionError { message, .. }) => {
                        return Err::<(), Box<dyn std::error::Error + Send + Sync>>(message.into());
                    }
                    SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => completed = true,
                    SessionFrame::Heartbeat if completed => return Ok(()),
                    _ => {}
                }
            }
            Err("the attachment ended before the turn".into())
        })
        .await??;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let rows = port.list().await?;
                if rows
                    .iter()
                    .any(|row| row.session_id == *id && row.state == HostedState::Idle)
                {
                    let (ack, frames) = port.attach(attach.clone()).await?;
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>((ack.head, frames));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    /// The visible user and assistant messages of `id`, oldest first.
    async fn messages_of(
        port: &HostConnection,
        id: &SessionId,
        generation: u32,
    ) -> TestResult<Vec<Message>> {
        use harw_protocol::items::{ContentPart, TurnItem};
        use harw_protocol::session_wire::{DisplayedForkRoleV1, HistoryParams};
        use harw_protocol::{Cursor, SessionFrame, TurnEvent};

        let text = |content: &[ContentPart]| {
            content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let frames = port
            .history(HistoryParams {
                session_id: id.clone(),
                before: Cursor {
                    generation,
                    durable: u64::MAX,
                    live: 0,
                },
                limit: 200,
            })
            .await?;
        Ok(frames
            .into_iter()
            .filter_map(|frame| match frame.frame {
                SessionFrame::Turn(TurnEvent::ItemAdded { item, .. }) => match item {
                    TurnItem::UserMessage(message) => Some((
                        message.id.as_str().to_owned(),
                        DisplayedForkRoleV1::User,
                        text(&message.content),
                    )),
                    TurnItem::AssistantMessage(message) => Some((
                        message.id.as_str().to_owned(),
                        DisplayedForkRoleV1::Assistant,
                        text(&message.content),
                    )),
                    _ => None,
                },
                _ => None,
            })
            .collect())
    }

    /// The texts a new fork starts with.
    async fn fork_texts(port: &HostConnection, id: &SessionId) -> TestResult<Vec<String>> {
        let (ack, _frames) = port
            .attach(harw_protocol::session_wire::AttachParams {
                session_id: id.clone(),
                from: None,
                profile: harw_protocol::StreamProfile::Full,
                tail_items: 200,
            })
            .await?;
        Ok(texts(&messages_of(port, id, ack.head.generation).await?))
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|(_, _, text)| text.clone()).collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_host_renames_and_forks_its_own_sessions_without_projects() -> TestResult {
        use harw_protocol::PortError;
        use harw_protocol::session_wire::{
            CreateInParams, DisplayedForkRowV1, DisplayedForkV1, ForkFrom, ProjectsParams,
            RenameParams, ShareMode, displayed_fork_body_v1,
        };

        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let host = LocalHost::open_client(config.clone(), echo_model())?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        assert_eq!(
            port.projects(ProjectsParams::default()).await?.share.mode,
            ShareMode::Continue
        );
        let source = port.create(CreateParams::default()).await?.session_id;
        let (_, first) = settled_turn(&port, &source, "first question").await?;
        drop(first);
        let (head, attached) = settled_turn(&port, &source, "second question").await?;

        let renamed = port
            .rename(RenameParams {
                session_id: source.clone(),
                title: "Own title".into(),
            })
            .await?;
        assert_eq!(renamed.session_id, source);
        assert_eq!(renamed.title.as_deref(), Some("Own title"));
        let titled = |rows: Vec<harw_protocol::session_wire::SessionSummary>| {
            rows.into_iter()
                .find(|row| row.session_id == source)
                .and_then(|row| row.title)
        };
        assert_eq!(titled(port.list().await?).as_deref(), Some("Own title"));

        let messages = messages_of(&port, &source, head.generation).await?;
        assert_eq!(
            texts(&messages),
            ["first question", "hi", "second question", "hi"]
        );
        let last = messages.last().ok_or("no message to fork from")?;
        let mut rows = Vec::new();
        for (id, role, text) in &messages {
            let body = displayed_fork_body_v1(text, &[])?;
            rows.push(DisplayedForkRowV1 {
                item_id: id.clone(),
                role: *role,
                body_digest: *harw_types::ContentDigest::of(&body).as_bytes(),
            });
        }
        let displayed = port
            .create(CreateParams {
                fork_from: Some(ForkFrom {
                    session_id: source.clone(),
                    before_item: last.0.clone(),
                    displayed: Some(DisplayedForkV1 {
                        head: harw_protocol::Cursor { live: 0, ..head },
                        rows,
                        durable_receipt: true,
                    }),
                }),
                ..CreateParams::default()
            })
            .await?
            .session_id;
        assert_ne!(displayed, source);
        assert_eq!(fork_texts(&port, &displayed).await?, texts(&messages));

        let before_second = port
            .create(CreateParams {
                fork_from: Some(ForkFrom {
                    session_id: source.clone(),
                    before_item: messages[2].0.clone(),
                    displayed: None,
                }),
                ..CreateParams::default()
            })
            .await?
            .session_id;
        assert_eq!(
            fork_texts(&port, &before_second).await?,
            ["first question", "hi"]
        );

        let refused = port
            .create_in(CreateInParams {
                project_key: "demo".into(),
                title: None,
            })
            .await;
        assert!(matches!(refused, Err(PortError::Denied(_))));
        for folder in [
            temp.path().join("projects"),
            config.workspace.join("projects"),
            config.workspace.join("demo"),
            config.state_dir.join("projects"),
        ] {
            assert!(!folder.exists());
        }

        drop(attached);
        drop(port);
        host.shutdown();
        drop(host);
        let host = LocalHost::open_client(config, echo_model())?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        assert_eq!(titled(port.list().await?).as_deref(), Some("Own title"));
        host.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_host_persists_sessions_across_restarts() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;

        let host = LocalHost::open(config.clone(), echo_model())?;
        let port = host.connect_owner()?;
        let ack = port.hello(hello()).await?;
        assert!(ack.granted.steer && ack.granted.approve);
        let created = port
            .create(CreateParams {
                workspace: None,
                title: Some("t".into()),
                fork_from: None,
            })
            .await?;
        drop(port);
        host.shutdown();
        drop(host);

        let host = LocalHost::open(config, echo_model())?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        let sessions = port.list().await?;
        assert!(
            sessions
                .iter()
                .any(|summary| summary.session_id == created.session_id)
        );
        drop(port);
        host.shutdown();
        Ok(())
    }

    #[test]
    fn the_factory_adds_a_title_job_only_with_records_and_consent() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = config_in(temp.path())?;
        let has_job = |factory: LocalCoreFactory| -> TestResult<bool> {
            Ok(factory
                .build(&SessionId::new(), None, wiring())?
                .title_job
                .is_some())
        };
        let titled = || {
            config
                .core_factory(echo_model())
                .with_title_records(config.host_state_dir())
        };
        assert!(!has_job(config.core_factory(echo_model()))?);
        assert!(has_job(titled())?);

        std::fs::write(
            config.home.join("profiles/default/config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\n\n[session]\ntitle_generation = false\n",
        )?;
        assert!(!has_job(titled())?);
        Ok(())
    }

    /// [`config_in`] with a default model, as every real profile has one.
    fn config_with_default_model(root: &Path) -> TestResult<LocalHostConfig> {
        let config = config_in(root)?;
        std::fs::write(
            config.home.join("profiles/default/config.toml"),
            "active_uia_definition = \"harwness.agent.fixture-uia@1\"\ndefault_model = \"named-model\"\n",
        )?;
        Ok(config)
    }

    /// Answers every call with the same text and notes the model of each title
    /// request. It pins no model, like the router of a real host.
    #[derive(Default)]
    struct RoutedModel(std::sync::Mutex<Vec<Option<String>>>);

    impl RoutedModel {
        fn title_requests(&self) -> Vec<Option<String>> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl ModelProvider for RoutedModel {
        fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
            if request.system_prompt.starts_with("Erzeuge einen Titel") {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request.model_id.map(|id| id.as_str().to_owned()));
            }
            Box::pin(async { Ok(harw_core::ModelResponse::text("Garden plan")) })
        }
    }

    async fn listed_title(port: &HostConnection, id: &SessionId) -> TestResult<Option<String>> {
        Ok(port
            .list()
            .await?
            .into_iter()
            .find(|row| row.session_id == *id)
            .and_then(|row| row.title))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_chat_names_itself_once_and_keeps_a_title_of_the_user() -> TestResult {
        use harw_protocol::session_wire::RenameParams;
        use std::time::Duration;

        let temp = tempfile::tempdir()?;
        let model = Arc::new(RoutedModel::default());
        let host = LocalHost::open_client(config_with_default_model(temp.path())?, model.clone())?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        let id = port.create(CreateParams::default()).await?.session_id;
        let (_, first) = settled_turn(&port, &id, "first question").await?;
        drop(first);
        let title = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(title) = listed_title(&port, &id).await? {
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(title);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(title, "Garden plan");
        // The model the chat's own turns use, and only one request.
        let once = [Some("named-model".to_owned())];
        assert_eq!(model.title_requests(), once);

        port.rename(RenameParams {
            session_id: id.clone(),
            title: "Own title".into(),
        })
        .await?;
        let (_, second) = settled_turn(&port, &id, "second question").await?;
        drop(second);
        assert_eq!(
            listed_title(&port, &id).await?.as_deref(),
            Some("Own title")
        );
        assert_eq!(model.title_requests(), once);
        host.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_title_given_at_creation_needs_no_title_job() -> TestResult {
        let temp = tempfile::tempdir()?;
        let model = Arc::new(RoutedModel::default());
        let host = LocalHost::open_client(config_with_default_model(temp.path())?, model.clone())?;
        let port = host.connect_owner()?;
        port.hello(hello()).await?;
        let id = port
            .create(CreateParams {
                title: Some("Given title".into()),
                ..CreateParams::default()
            })
            .await?
            .session_id;
        let (_, frames) = settled_turn(&port, &id, "first question").await?;
        drop(frames);
        // A job starts before the turn settles; give its request time to show.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            listed_title(&port, &id).await?.as_deref(),
            Some("Given title")
        );
        assert!(model.title_requests().is_empty());
        host.shutdown();
        Ok(())
    }
}
