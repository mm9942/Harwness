//! The run plan: a validated request plus trusted config becomes the
//! inspectable `podman` argument vectors of one container's lifecycle.
//! Nothing is executed here.
//!
//! # What the model controls and what it does not
//! The request carries an image (already resolved from an alias), a profile
//! name, a command, an optional relative working directory, allowlisted
//! environment entries and an optional shorter timeout. Everything else is
//! fixed by the profile or by trusted config: mounts, network, capabilities,
//! user namespace, memory, process count, pull policy, labels.
//!
//! # The lifecycle
//! There is no `run`: it would start the workload before anything could be
//! checked, and a short-lived command may be gone (`--rm`) before an inspect.
//! The caller runs [`Stage`]s in this order:
//! 0. [`ContainerPlan::revalidate_sources`]: the bind sources are still the
//!    directories that were checked.
//! 1. `Create` prints the container id; parse it with [`ContainerId::parse`].
//! 2. `Inspect(&id)`; feed the facts to [`ContainerPlan::verify`].
//! 3. `revalidate_sources` again, then `Start(&id)` only when every dimension
//!    is enforced, else `Remove(&id)`.
//!
//! Every step after `create` takes the id, never the name, so the container
//! that was verified is the one that starts even if another client of the
//! engine reuses the name in between.
//!
//! # The create vector
//! ```text
//! [--connection=NAME] create --rm --pull=never --name=harw-<run> [--cidfile=P]
//!   --label=harw.owner=<o> --label=harw.run=<r> --label=harw.profile=<p>
//!   --network=none --read-only --cap-drop=all --security-opt=no-new-privileges
//!   --pids-limit=<n> --memory=<n>m --memory-swap=<n>m --userns=keep-id --timeout=<s>
//!   --mount=... [--mount=...]  --workdir=/workspace[/<rel>]  [--env=K=V]
//!   -- <image@sha256:...> <command...>
//! ```
//! `--` ends option parsing and the image is the first positional argument,
//! so neither the image nor any command word can be read as an engine flag.
//! Podman 4.9.3 accepts `--` before the image (checked); Docker is not
//! covered by this crate.

use std::process::{Command, Stdio};

use crate::container_id::ContainerId;
use crate::digest::argv_sha256_hex;
use crate::env::{DEFAULT_ENV_ALLOW, check_key, check_value, engine_environment};
use crate::error::ContainerPolicyError;
use crate::hostpath::HostPath;
use crate::image::ImageRef;
#[cfg(target_os = "linux")]
use crate::mount::WorkerBrokerSocket;
use crate::mount::{ExpectedMount, Mount};
use crate::profile::Profile;
use crate::readback::{Dimension, Enforcement, InspectFacts, Readback, verify};
use crate::validate::{check_abs_path, check_label_value, check_name, check_rel_path};

/// Fixed destination of the workspace inside the container.
pub const WORKSPACE_DST: &str = "/workspace";
/// Fixed destination of the cache volume inside the container.
pub const CACHE_DST: &str = "/cache";

/// Most command words accepted.
const MAX_COMMAND_ARGS: usize = 256;
/// Longest single command word in bytes.
const MAX_ARG_BYTES: usize = 8192;
/// Longest whole command in bytes.
const MAX_COMMAND_BYTES: usize = 64 * 1024;
/// Most environment entries accepted.
const MAX_ENV_ENTRIES: usize = 32;

/// Trusted per-run configuration. Never built from model input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    executable: String,
    workspace: HostPath,
    run_id: String,
    owner: String,
    connection: Option<String>,
    cache_volume: Option<String>,
    extra_mounts: Vec<Mount>,
    env_allow: Vec<String>,
    cidfile: Option<String>,
}

impl RunConfig {
    /// Starts a configuration.
    ///
    /// `executable` is an absolute path whose file name is `podman` (no
    /// `PATH` search). `workspace` is a [`HostPath`], resolved and checked on the host.
    /// `run_id` is `[a-z0-9][a-z0-9._-]{0,47}` and names the container
    /// (`harw-<run_id>`). `owner` is a label value that identifies the
    /// session or runner.
    ///
    /// # Errors
    /// The first rule that a value breaks.
    pub fn new(
        executable: &str,
        workspace: &HostPath,
        run_id: &str,
        owner: &str,
    ) -> Result<Self, ContainerPolicyError> {
        check_abs_path(executable)?;
        if executable.rsplit('/').next() != Some("podman") {
            return Err(ContainerPolicyError::InvalidPath(
                "the engine executable must be named podman",
            ));
        }
        check_name(run_id, 48, "run id")?;
        check_label_value(owner, "owner")?;
        Ok(Self {
            executable: executable.to_owned(),
            workspace: workspace.clone(),
            run_id: run_id.to_owned(),
            owner: owner.to_owned(),
            connection: None,
            cache_volume: None,
            extra_mounts: Vec::new(),
            env_allow: DEFAULT_ENV_ALLOW.iter().map(|k| (*k).to_owned()).collect(),
            cidfile: None,
        })
    }

    /// Uses a named remote connection (`podman --connection NAME`).
    ///
    /// Bind mounts are local only: a remote engine would resolve the path on
    /// its own host, where the local checks prove nothing. `build` therefore
    /// refuses a plan that has a remote connection and a bind mount.
    ///
    /// # Errors
    /// An invalid connection name.
    pub fn with_connection(mut self, name: &str) -> Result<Self, ContainerPolicyError> {
        check_name(name, 64, "connection")?;
        self.connection = Some(name.to_owned());
        Ok(self)
    }

    /// Names the cache volume mounted at `/cache` in the build profile.
    ///
    /// # Errors
    /// An invalid volume name.
    pub fn with_cache_volume(mut self, name: &str) -> Result<Self, ContainerPolicyError> {
        check_name(name, 64, "cache volume")?;
        self.cache_volume = Some(name.to_owned());
        Ok(self)
    }

    /// Adds a trusted extra mount. Its destination must be unused.
    ///
    /// # Errors
    /// A destination that is `/workspace`, `/cache` or already used.
    pub fn with_mount(mut self, mount: Mount) -> Result<Self, ContainerPolicyError> {
        let used = mount.dst() == WORKSPACE_DST
            || mount.dst() == CACHE_DST
            || self.extra_mounts.iter().any(|m| m.dst() == mount.dst());
        if used {
            return Err(ContainerPolicyError::InvalidMount(
                "destination already used",
            ));
        }
        self.extra_mounts.push(mount);
        Ok(self)
    }

    /// Replaces the container environment allowlist.
    ///
    /// # Errors
    /// An invalid environment key.
    pub fn with_env_allow<'a>(
        mut self,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, ContainerPolicyError> {
        let mut allow = Vec::new();
        for key in keys {
            check_key(key)?;
            allow.push(key.to_owned());
        }
        self.env_allow = allow;
        Ok(self)
    }

    /// Writes the container id to this absolute path (`--cidfile`).
    ///
    /// # Errors
    /// An invalid path.
    pub fn with_cidfile(mut self, path: &str) -> Result<Self, ContainerPolicyError> {
        check_abs_path(path)?;
        self.cidfile = Some(path.to_owned());
        Ok(self)
    }
}

/// What the model asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    image: ImageRef,
    profile: Profile,
    command: Vec<String>,
    workdir: Option<String>,
    env: Vec<(String, String)>,
    timeout_s: Option<u32>,
}

impl RunRequest {
    /// A request to run `command` in `image` under `profile`.
    ///
    /// # Errors
    /// An empty, oversized or NUL-containing command.
    pub fn new(
        image: ImageRef,
        profile: Profile,
        command: Vec<String>,
    ) -> Result<Self, ContainerPolicyError> {
        let err = ContainerPolicyError::InvalidCommand;
        if command.is_empty() {
            return Err(err("empty"));
        }
        if command.len() > MAX_COMMAND_ARGS {
            return Err(err("too many words"));
        }
        if command.first().is_some_and(String::is_empty) {
            return Err(err("empty program"));
        }
        let mut total = 0usize;
        for word in &command {
            if word.len() > MAX_ARG_BYTES {
                return Err(err("a word is too long"));
            }
            if word.contains('\0') {
                return Err(err("NUL in a word"));
            }
            total += word.len();
        }
        if total > MAX_COMMAND_BYTES {
            return Err(err("too long"));
        }
        Ok(Self {
            image,
            profile,
            command,
            workdir: None,
            env: Vec::new(),
            timeout_s: None,
        })
    }

    /// Sets a working directory relative to `/workspace`.
    ///
    /// # Errors
    /// An absolute path, `..`, or a forbidden character.
    pub fn with_workdir(mut self, relative: &str) -> Result<Self, ContainerPolicyError> {
        check_rel_path(relative)?;
        self.workdir = Some(relative.to_owned());
        Ok(self)
    }

    /// Adds an environment entry. The key is checked against the config
    /// allowlist when the plan is built.
    ///
    /// # Errors
    /// A malformed key or value, or too many entries.
    pub fn with_env(mut self, key: &str, value: &str) -> Result<Self, ContainerPolicyError> {
        check_key(key)?;
        check_value(value)?;
        if self.env.len() >= MAX_ENV_ENTRIES {
            return Err(ContainerPolicyError::InvalidEnv("too many entries"));
        }
        self.env.push((key.to_owned(), value.to_owned()));
        Ok(self)
    }

    /// Asks for a timeout shorter than the profile ceiling. Longer values are
    /// clamped to the ceiling, zero to one second.
    #[must_use]
    pub fn with_timeout_s(mut self, seconds: u32) -> Self {
        self.timeout_s = Some(seconds);
        self
    }
}

/// What the engine must report after creation; input of
/// [`crate::readback::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    /// Every mount the engine must report, and no other.
    pub mounts: Vec<ExpectedMount>,
    /// Memory ceiling in bytes.
    pub memory_bytes: i64,
    /// Process ceiling.
    pub pids_limit: i64,
    /// Wall-time ceiling in seconds (the effective, clamped timeout).
    pub timeout_s: u32,
}

/// One step of the container lifecycle (see the module docs for the order).
/// The steps after `Create` carry the [`ContainerId`] that `create` printed,
/// so none of them can be built from a name. `Start` needs more than an id: a
/// [`VerifiedContainer`], which exists only after verification.
///
/// A plain id cannot start a container (this must not compile):
///
/// ```compile_fail
/// use harw_tool_container::{ContainerId, Stage};
///
/// if let Ok(id) = ContainerId::parse(&"ab12".repeat(16)) {
///     let _ = Stage::Start(&id);
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage<'a> {
    /// Read rootless mode from the same configured engine used by the job.
    Rootless,
    /// `create`: the container exists but nothing runs yet.
    Create,
    /// `inspect`: read back what the engine actually applied.
    Inspect(&'a ContainerId),
    /// Lookup by the generated name to reconcile a lost create result.
    InspectRun,
    /// `start --attach`: run the workload and stream its output. Only with a
    /// [`VerifiedContainer`], which [`ContainerPlan::authorize_start`] hands
    /// out after identity, read-back and source revalidation all hold.
    Start(&'a VerifiedContainer),
    /// `rm --force`: discard a container that failed verification.
    Remove(&'a ContainerId),
}

/// Proof that a created container was verified against its plan: it is the
/// one `create` returned, the engine applied every requested restriction, and
/// the bind sources still are the directories that were checked.
///
/// There is no public constructor: only [`ContainerPlan::authorize_start`]
/// makes one, and `Stage::Start` takes nothing else, so a caller cannot start
/// a container it did not verify by forgetting a step. The token belongs to
/// one plan; another plan refuses it.
///
/// It cannot be built by hand either (this must not compile):
///
/// ```compile_fail
/// use harw_tool_container::{ContainerId, VerifiedContainer};
///
/// if let Ok(id) = ContainerId::parse(&"ab12".repeat(16)) {
///     let _ = VerifiedContainer { id, plan: String::new() };
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedContainer {
    id: ContainerId,
    plan: String,
}

impl VerifiedContainer {
    /// The verified container's id.
    #[must_use]
    pub fn id(&self) -> &ContainerId {
        &self.id
    }
}

/// Why a container may not be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartRefusal {
    /// A bind source is not the directory that was checked any more.
    Sources(ContainerPolicyError),
    /// The engine did not enforce everything (or did not report it); the
    /// read-back says which dimension.
    NotEnforced(Readback),
}

/// A validated, inspectable container run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerPlan {
    executable: String,
    connection: Option<String>,
    create: Vec<String>,
    name: String,
    owner: String,
    run_id: String,
    profile: Profile,
    image: ImageRef,
    timeout_s: u32,
    expected: Expected,
    mounts: Vec<Mount>,
    approval: String,
    worker_origin: Option<(String, String)>,
    /// Digest of the whole create vector: names this plan for its tokens.
    fingerprint: String,
}

impl ContainerPlan {
    /// Builds the plan.
    ///
    /// # Errors
    /// Any rule broken by the config, the request, or their combination
    /// (an extra writable mount in the hermetic profile, an environment key
    /// off the allowlist, a workspace in a denied tree).
    pub fn build(config: &RunConfig, request: &RunRequest) -> Result<Self, ContainerPolicyError> {
        Self::build_with_mount(config, request, None)
    }

    /// Plans an admitted broker worker. The socket belongs to the job owner,
    /// and the command comes from the embedded child dispatcher.
    ///
    /// # Errors
    /// Only a local hermetic plan without supplemental mounts is accepted.
    #[cfg(target_os = "linux")]
    pub fn for_broker_worker(
        config: &RunConfig,
        request: &RunRequest,
        socket: &WorkerBrokerSocket,
        source: &str,
        child_session: &str,
    ) -> Result<Self, ContainerPolicyError> {
        if request.profile != Profile::Hermetic
            || config.connection.is_some()
            || config.cache_volume.is_some()
            || !config.extra_mounts.is_empty()
        {
            return Err(ContainerPolicyError::InvalidMount(
                "worker needs a local hermetic plan without extra mounts",
            ));
        }
        check_label_value(source, "worker source")?;
        check_label_value(child_session, "worker child session")?;
        Self::build_with_mount(
            config,
            request,
            Some((
                Mount::worker_broker(socket),
                (source.to_owned(), child_session.to_owned()),
            )),
        )
    }

    fn build_with_mount(
        config: &RunConfig,
        request: &RunRequest,
        broker_mount: Option<(Mount, (String, String))>,
    ) -> Result<Self, ContainerPolicyError> {
        let worker_origin = broker_mount.as_ref().map(|(_, origin)| origin.clone());
        let profile = request.profile;
        let limits = profile.limits();
        let timeout_s = request
            .timeout_s
            .map_or(limits.timeout_s, |t| t.clamp(1, limits.timeout_s));

        let mut mounts = vec![Mount::bind(
            &config.workspace,
            WORKSPACE_DST,
            profile.workspace_read_only(),
        )?];
        if profile.allows_cache()
            && let Some(volume) = &config.cache_volume
        {
            mounts.push(Mount::volume(volume, CACHE_DST, false)?);
        }
        for extra in &config.extra_mounts {
            if profile == Profile::Hermetic && !extra.read_only() {
                return Err(ContainerPolicyError::InvalidMount(
                    "the hermetic profile allows read-only mounts only",
                ));
            }
            mounts.push(extra.clone());
        }
        mounts.extend(broker_mount.map(|(mount, _)| mount));

        // A bind source was resolved and checked on THIS host. With
        // `--connection` the engine runs elsewhere and resolves the same
        // string there: `/srv/ws` can be harmless here and `/etc`, a daemon
        // socket or another directory on the engine host. Fail closed until
        // a trusted worker attests a canonical path on the engine host.
        if config.connection.is_some() && mounts.iter().any(Mount::is_bind) {
            return Err(ContainerPolicyError::InvalidMount(
                "bind mounts are local only: a remote engine resolves the path on its own host",
            ));
        }

        let mut seen: Vec<&str> = Vec::new();
        for (key, _) in &request.env {
            if !config.env_allow.iter().any(|allowed| allowed == key) {
                return Err(ContainerPolicyError::EnvKeyNotAllowed);
            }
            if seen.contains(&key.as_str()) {
                return Err(ContainerPolicyError::InvalidEnv("duplicate key"));
            }
            seen.push(key);
        }

        let name = format!("harw-{}", config.run_id);
        let workdir = request.workdir.as_ref().map_or_else(
            || WORKSPACE_DST.to_owned(),
            |rel| format!("{WORKSPACE_DST}/{rel}"),
        );

        let mut args: Vec<String> = Vec::new();
        if let Some(connection) = &config.connection {
            args.push(format!("--connection={connection}"));
        }
        args.extend(["create", "--rm", "--pull=never"].map(str::to_owned));
        if let Some((source, child)) = &worker_origin {
            args.push("--interactive".to_owned());
            args.push("--entrypoint=/opt/harw-worker/runner".to_owned());
            args.push(format!("--label=harw.worker-source={source}"));
            args.push(format!("--label=harw.worker-child={child}"));
        }
        args.push(format!("--name={name}"));
        if let Some(cidfile) = &config.cidfile {
            args.push(format!("--cidfile={cidfile}"));
        }
        args.push(format!("--label=harw.owner={}", config.owner));
        args.push(format!("--label=harw.run={}", config.run_id));
        args.push(format!("--label=harw.profile={profile}"));
        args.extend(
            [
                "--network=none",
                "--read-only",
                "--cap-drop=all",
                "--security-opt=no-new-privileges",
            ]
            .map(str::to_owned),
        );
        args.push(format!("--pids-limit={}", limits.pids));
        args.push(format!("--memory={}m", limits.memory_mib));
        // Podman defaults swap to twice the memory limit; equal values mean no swap.
        args.push(format!("--memory-swap={}m", limits.memory_mib));
        args.push("--userns=keep-id".to_owned());
        args.push(format!("--timeout={timeout_s}"));
        for mount in &mounts {
            args.push(mount.to_arg());
        }
        args.push(format!("--workdir={workdir}"));
        for (key, value) in &request.env {
            args.push(format!("--env={key}={value}"));
        }
        args.push("--".to_owned());
        args.push(request.image.to_arg());
        args.extend(request.command.iter().cloned());

        let expected = Expected {
            mounts: mounts.iter().map(Mount::expectation).collect(),
            memory_bytes: i64::from(limits.memory_mib) * 1024 * 1024,
            pids_limit: i64::from(limits.pids),
            timeout_s,
        };
        let approval = approval_text(config, request, &mounts, timeout_s, &workdir);
        Ok(Self {
            executable: config.executable.clone(),
            connection: config.connection.clone(),
            fingerprint: argv_sha256_hex(&args),
            create: args,
            name,
            owner: config.owner.clone(),
            run_id: config.run_id.clone(),
            profile,
            image: request.image.clone(),
            timeout_s,
            expected,
            mounts,
            approval,
            worker_origin,
        })
    }

    /// Whether the admitted worker entry owns this plan's broker endpoint.
    #[must_use]
    pub fn has_worker_broker(&self) -> bool {
        self.worker_origin.is_some()
    }

    /// Existing admitting manager source and exact child session.
    #[must_use]
    pub fn worker_origin(&self) -> Option<(&str, &str)> {
        self.worker_origin
            .as_ref()
            .map(|(source, child)| (source.as_str(), child.as_str()))
    }

    /// The engine executable (absolute path).
    #[must_use]
    pub fn executable(&self) -> &str {
        &self.executable
    }

    /// The operator-configured engine connection, if selected.
    #[must_use]
    pub fn connection(&self) -> Option<&str> {
        self.connection.as_deref()
    }

    /// The `create` argument vector, one element per argument.
    ///
    /// There is deliberately no `run`: `run` starts the workload before
    /// anything can be checked, and a short-lived command may be gone (`--rm`)
    /// before an inspect. The sequence is `create` → inspect → verify with
    /// [`crate::readback::verify`] → `start`, and `rm` when verification
    /// fails (see [`Stage`]).
    #[must_use]
    pub fn create_args(&self) -> &[String] {
        &self.create
    }

    /// The argument vector of `stage`.
    ///
    /// # Errors
    /// [`ContainerPolicyError::NotVerifiedForThisPlan`] when a `Start` token
    /// was issued by another plan.
    pub fn stage_args(&self, stage: Stage<'_>) -> Result<Vec<String>, ContainerPolicyError> {
        let mut args: Vec<String> = Vec::new();
        if let Some(connection) = &self.connection {
            args.push(format!("--connection={connection}"));
        }
        let id = match stage {
            Stage::Rootless => {
                args.extend(["info", "--format", "{{.Host.Security.Rootless}}"].map(str::to_owned));
                return Ok(args);
            }
            Stage::Create => return Ok(self.create.clone()),
            Stage::InspectRun => {
                args.extend(["inspect", "--type=container", "--"].map(str::to_owned));
                args.push(self.name.clone());
                return Ok(args);
            }
            Stage::Inspect(id) => {
                args.extend(["inspect", "--type=container"].map(str::to_owned));
                id
            }
            Stage::Start(verified) => {
                if verified.plan != self.fingerprint {
                    return Err(ContainerPolicyError::NotVerifiedForThisPlan);
                }
                args.extend(["start", "--attach"].map(str::to_owned));
                if self.has_worker_broker() {
                    args.push("--interactive".to_owned());
                }
                verified.id()
            }
            Stage::Remove(id) => {
                args.extend(["rm", "--force", "--ignore"].map(str::to_owned));
                id
            }
        };
        args.push("--".to_owned());
        args.push(id.as_str().to_owned());
        Ok(args)
    }

    /// Decides whether the created container `id` may be started, and if so
    /// hands out the only token `Stage::Start` accepts.
    ///
    /// It requires, in this order: the bind sources are still the directories
    /// that were checked ([`Self::revalidate_sources`]); the engine reported
    /// exactly this container and enforced every requested restriction
    /// ([`Self::verify`], all dimensions enforced). Anything weaker is a
    /// refusal, and the caller removes the container (`Stage::Remove`).
    ///
    /// # Errors
    /// [`StartRefusal`] with the reason.
    pub fn authorize_start(
        &self,
        id: &ContainerId,
        facts: &InspectFacts,
    ) -> Result<VerifiedContainer, StartRefusal> {
        self.revalidate_sources().map_err(StartRefusal::Sources)?;
        let readback = self.verify(id, facts);
        if !readback.all_enforced() {
            return Err(StartRefusal::NotEnforced(readback));
        }
        Ok(VerifiedContainer {
            id: id.clone(),
            plan: self.fingerprint.clone(),
        })
    }

    /// Judges the inspect facts of the container `id`: every dimension of
    /// [`crate::readback::verify`] plus [`Dimension::Identity`], which is
    /// enforced only when the engine reports exactly this id. Start only when
    /// [`Readback::all_enforced`] holds.
    #[must_use]
    pub fn verify(&self, id: &ContainerId, facts: &InspectFacts) -> Readback {
        let identity = match facts.id.as_deref() {
            Some(reported) if reported == id.as_str() => Enforcement::Enforced,
            Some(_) => Enforcement::NotEnforced,
            None => Enforcement::Unverifiable,
        };
        verify(&self.expected, facts).with_entry(Dimension::Identity, identity)
    }

    /// Revalidates every bind source (see [`crate::HostPath::revalidate`]).
    /// Call it immediately before the `Create` stage and again immediately
    /// before `Start`: a source that was replaced in between (a symlink, a
    /// different directory, a new socket) is refused.
    ///
    /// # Errors
    /// [`ContainerPolicyError::InvalidMount`] when a source changed.
    pub fn revalidate_sources(&self) -> Result<(), ContainerPolicyError> {
        self.mounts.iter().try_for_each(Mount::revalidate)
    }

    /// The exact owner and run labels persisted for cleanup.
    #[must_use]
    pub fn run_owner(&self) -> (&str, &str) {
        (&self.owner, &self.run_id)
    }

    /// Verifies recovered ownership before using a name lookup's immutable ID.
    #[must_use]
    pub fn matches_run(&self, name: &str, owner: &str, run_id: &str, profile: &str) -> bool {
        name.strip_prefix('/').unwrap_or(name) == self.name
            && owner == self.owner
            && run_id == self.run_id
            && profile == self.profile.as_str()
    }

    /// The container name (`harw-<run id>`). It labels the container for
    /// humans and cleanup; no stage after `create` uses it.
    #[must_use]
    pub fn container_name(&self) -> &str {
        &self.name
    }

    /// The profile.
    #[must_use]
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// The image.
    #[must_use]
    pub fn image(&self) -> &ImageRef {
        &self.image
    }

    /// The effective timeout after clamping.
    #[must_use]
    pub fn timeout_s(&self) -> u32 {
        self.timeout_s
    }

    /// What the engine must report after creation.
    #[must_use]
    pub fn expected(&self) -> &Expected {
        &self.expected
    }

    /// Canonical approval text. Two plans with the same text are the same
    /// grant; any change to image, profile, mounts, environment keys,
    /// timeout, working directory or command changes the text.
    #[must_use]
    pub fn approval_text(&self) -> &str {
        &self.approval
    }

    /// The argument vector with environment values hidden, for logs.
    #[must_use]
    pub fn redacted_args(&self) -> Vec<String> {
        self.create
            .iter()
            .map(|arg| match arg.strip_prefix("--env=") {
                Some(rest) => {
                    let key = rest.split_once('=').map_or(rest, |(k, _)| k);
                    format!("--env={key}=***")
                }
                None => arg.clone(),
            })
            .collect()
    }

    /// Builds the process description. The environment is cleared and then
    /// built here from the allowlist ([`crate::env::engine_environment`]):
    /// `lookup` only supplies values for the few allowed names, so a variable
    /// that would redirect the engine (`CONTAINER_HOST`, ...) can never be
    /// passed in, and remote mode follows the plan's connection. Stdin is
    /// closed. Constructing the command does not start anything.
    ///
    /// # Errors
    /// As [`Self::stage_args`].
    pub fn to_command(
        &self,
        stage: Stage<'_>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Command, ContainerPolicyError> {
        let mut command = Command::new(&self.executable);
        command.args(self.stage_args(stage)?);
        command.env_clear();
        command.envs(engine_environment(lookup, self.connection.is_some()));
        command.stdin(Stdio::null());
        Ok(command)
    }
}

/// Digest of the environment key/value pairs, in key order. The values are
/// never shown, but any change of a value changes the digest, so a grant
/// cannot be reused for different behaviour. A low-entropy value could be
/// guessed from its digest: keep secrets out of requested environments.
fn env_fingerprint(env: &[(String, String)]) -> String {
    let mut pairs: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    argv_sha256_hex(&pairs)
}

/// The approval text binds the full command by digest and shows only its
/// length. No part of it is shown or persisted, not even the program: the
/// first word is free text too and may carry a token or a line break that
/// would forge an approval field.
fn approval_text(
    config: &RunConfig,
    request: &RunRequest,
    mounts: &[Mount],
    timeout_s: u32,
    workdir: &str,
) -> String {
    let mount_list: Vec<String> = mounts.iter().map(Mount::to_arg).collect();
    let env_keys: Vec<&str> = request.env.iter().map(|(k, _)| k.as_str()).collect();
    format!(
        "engine=podman\nconnection={}\nimage={}\nprofile={}\nnetwork=none\nmounts={:?}\n\
         env_keys={:?}\ntimeout_s={timeout_s}\nworkdir={workdir}\nargc={}\n\
         command_sha256={}\nenv_sha256={}",
        config.connection.as_deref().unwrap_or("local"),
        request.image.to_arg(),
        request.profile,
        mount_list,
        env_keys,
        request.command.len(),
        argv_sha256_hex(&request.command),
        env_fingerprint(&request.env),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount::MountKind;
    use crate::readback::ObservedMount;
    use crate::test_support::{TestResult, ensure};

    fn host(path: &str) -> Result<HostPath, ContainerPolicyError> {
        HostPath::lexical(path)
    }

    fn ws() -> Result<HostPath, ContainerPolicyError> {
        host("/srv/ws")
    }

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn image() -> Result<ImageRef, ContainerPolicyError> {
        ImageRef::parse(&format!("docker.io/library/rust@sha256:{HEX}"))
    }

    fn config() -> Result<RunConfig, ContainerPolicyError> {
        RunConfig::new("/usr/bin/podman", &ws()?, "r1", "ses1")
    }

    fn cmd(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn request(profile: Profile) -> Result<RunRequest, ContainerPolicyError> {
        RunRequest::new(image()?, profile, cmd(&["cargo", "check"]))
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_worker_socket_is_exact_and_generic_workspace_stays_socket_free() -> TestResult {
        use std::{fs, os::unix::fs::DirBuilderExt as _};
        with_real_plan("workera", |_, base| {
            let staging = base.join("broker");
            fs::DirBuilder::new().mode(0o700).create(&staging)?;
            let (endpoint, _listener) = WorkerBrokerSocket::bind(&staging)?;
            assert!(HostPath::canonicalize(&staging.to_string_lossy()).is_err());
            let ws = HostPath::canonicalize(&base.join("ws").to_string_lossy())?;
            let config = RunConfig::new("/usr/bin/podman", &ws, "workera", "ses1")?;
            let request = request(Profile::Hermetic)?;
            let plan = ContainerPlan::for_broker_worker(
                &config,
                &request,
                &endpoint,
                "manager-inc-a",
                "child-a",
            )?;
            let id = cid()?;
            let valid = id_facts(&plan, &id);
            let token = plan
                .authorize_start(&id, &valid)
                .map_err(|e| crate::test_support::TestError::Unexpected(format!("{e:?}")))?;
            assert!(plan.create_args().iter().any(|arg| arg == "--network=none"));
            let start = plan.stage_args(Stage::Start(&token))?;
            assert!(start.iter().any(|arg| arg == "--interactive"));
            assert!(
                ContainerPlan::build(&config, &request)?
                    .stage_args(Stage::Start(&token))
                    .is_err()
            );
            let mut absent = valid.clone();
            if let Some(mounts) = &mut absent.mounts {
                mounts.pop();
            }
            assert!(plan.authorize_start(&id, &absent).is_err());
            fs::remove_file(staging.join("broker.sock"))?;
            assert!(plan.authorize_start(&id, &valid).is_err());
            Ok(())
        })
    }

    #[test]
    fn hermetic_argv_is_exact() -> TestResult {
        let plan = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        let want = strings(&[
            "create",
            "--rm",
            "--pull=never",
            "--name=harw-r1",
            "--label=harw.owner=ses1",
            "--label=harw.run=r1",
            "--label=harw.profile=hermetic",
            "--network=none",
            "--read-only",
            "--cap-drop=all",
            "--security-opt=no-new-privileges",
            "--pids-limit=256",
            "--memory=1024m",
            "--memory-swap=1024m",
            "--userns=keep-id",
            "--timeout=300",
            "--mount=type=bind,src=/srv/ws,dst=/workspace,ro,bind-nonrecursive",
            "--workdir=/workspace",
            "--",
            &format!("docker.io/library/rust@sha256:{HEX}"),
            "cargo",
            "check",
        ]);
        ensure(
            plan.create_args() == want.as_slice(),
            &format!("{:?}", plan.create_args()),
        )?;
        ensure(plan.executable() == "/usr/bin/podman", "executable")?;
        ensure(plan.container_name() == "harw-r1", "name")
    }

    #[test]
    fn build_profile_is_writable_with_a_cache() -> TestResult {
        let cfg = config()?.with_cache_volume("harw-cargo")?;
        let plan = ContainerPlan::build(&cfg, &request(Profile::Build)?)?;
        let a = plan.create_args();
        ensure(
            a.contains(
                &"--mount=type=bind,src=/srv/ws,dst=/workspace,bind-nonrecursive".to_owned(),
            ),
            "workspace rw",
        )?;
        ensure(
            a.contains(&"--mount=type=volume,src=harw-cargo,dst=/cache".to_owned()),
            "cache",
        )?;
        ensure(a.contains(&"--memory=4096m".to_owned()), "memory")?;
        ensure(
            a.contains(&"--memory-swap=4096m".to_owned()),
            "no swap beyond memory",
        )?;
        ensure(a.contains(&"--pids-limit=512".to_owned()), "pids")?;
        ensure(a.contains(&"--timeout=1800".to_owned()), "timeout")?;
        ensure(a.contains(&"--network=none".to_owned()), "still no network")
    }

    #[test]
    fn hermetic_never_mounts_the_cache() -> TestResult {
        let cfg = config()?.with_cache_volume("harw-cargo")?;
        let plan = ContainerPlan::build(&cfg, &request(Profile::Hermetic)?)?;
        ensure(
            !plan.create_args().iter().any(|a| a.contains("type=volume")),
            "no volume",
        )
    }

    #[test]
    fn hardening_flags_are_always_present() -> TestResult {
        for profile in Profile::ALL {
            let plan = ContainerPlan::build(&config()?, &request(profile)?)?;
            for flag in [
                "--rm",
                "--pull=never",
                "--network=none",
                "--read-only",
                "--cap-drop=all",
                "--security-opt=no-new-privileges",
                "--userns=keep-id",
            ] {
                ensure(plan.create_args().iter().any(|a| a == flag), flag)?;
            }
        }
        Ok(())
    }

    #[test]
    fn the_image_follows_the_separator_and_the_command_follows_the_image() -> TestResult {
        let req = RunRequest::new(
            image()?,
            Profile::Hermetic,
            cmd(&["--privileged", "-v", "/:/host"]),
        )?;
        let plan = ContainerPlan::build(&config()?, &req)?;
        let a = plan.create_args();
        let sep = a
            .iter()
            .position(|x| x == "--")
            .ok_or_else(|| crate::test_support::TestError::Unexpected("no separator".to_owned()))?;
        ensure(
            a[sep + 1] == format!("docker.io/library/rust@sha256:{HEX}"),
            "image",
        )?;
        ensure(
            a[sep + 2..] == ["--privileged", "-v", "/:/host"],
            "command verbatim",
        )?;
        ensure(
            !a[..sep].iter().any(|x| x == "--privileged" || x == "-v"),
            "no injected option before the separator",
        )
    }

    #[test]
    fn timeout_is_clamped_to_the_profile_ceiling() -> TestResult {
        let long = request(Profile::Hermetic)?.with_timeout_s(99_999);
        ensure(
            ContainerPlan::build(&config()?, &long)?.timeout_s() == 300,
            "ceiling",
        )?;
        let short = request(Profile::Hermetic)?.with_timeout_s(30);
        ensure(
            ContainerPlan::build(&config()?, &short)?.timeout_s() == 30,
            "shorter",
        )?;
        let zero = request(Profile::Hermetic)?.with_timeout_s(0);
        ensure(
            ContainerPlan::build(&config()?, &zero)?.timeout_s() == 1,
            "floor",
        )
    }

    #[test]
    fn a_remote_connection_is_refused_while_binds_are_local_only() -> TestResult {
        let cfg = config()?.with_connection("pi")?;
        let refused = ContainerPlan::build(&cfg, &request(Profile::Hermetic)?);
        ensure(
            matches!(refused, Err(ContainerPolicyError::InvalidMount(_))),
            "the workspace bind was resolved here, not on the engine host",
        )?;
        ensure(config()?.with_connection("a b").is_err(), "bad name")
    }

    #[test]
    fn a_cidfile_is_passed_when_configured() -> TestResult {
        let cfg = config()?.with_cidfile("/srv/job/cid")?;
        let plan = ContainerPlan::build(&cfg, &request(Profile::Hermetic)?)?;
        ensure(
            plan.create_args()
                .contains(&"--cidfile=/srv/job/cid".to_owned()),
            "cidfile",
        )?;
        ensure(config()?.with_cidfile("relative").is_err(), "relative")
    }

    #[test]
    fn environment_is_allowlisted_deduplicated_and_redacted() -> TestResult {
        let ok = request(Profile::Hermetic)?.with_env("RUST_LOG", "secret-looking")?;
        let plan = ContainerPlan::build(&config()?, &ok)?;
        ensure(
            plan.create_args()
                .contains(&"--env=RUST_LOG=secret-looking".to_owned()),
            "passed",
        )?;
        ensure(
            plan.redacted_args()
                .contains(&"--env=RUST_LOG=***".to_owned()),
            "redacted",
        )?;
        ensure(
            !plan
                .redacted_args()
                .iter()
                .any(|a| a.contains("secret-looking")),
            "value hidden",
        )?;
        let off = request(Profile::Hermetic)?.with_env("AWS_SECRET_ACCESS_KEY", "x")?;
        ensure(
            ContainerPlan::build(&config()?, &off) == Err(ContainerPolicyError::EnvKeyNotAllowed),
            "not on the allowlist",
        )?;
        let dup = request(Profile::Hermetic)?
            .with_env("CI", "1")?
            .with_env("CI", "2")?;
        ensure(ContainerPlan::build(&config()?, &dup).is_err(), "duplicate")?;
        let widened = config()?.with_env_allow(["MY_FLAG"])?;
        let req = request(Profile::Hermetic)?.with_env("MY_FLAG", "1")?;
        ensure(
            ContainerPlan::build(&widened, &req).is_ok(),
            "configured key",
        )?;
        let default_key = request(Profile::Hermetic)?.with_env("CI", "1")?;
        ensure(
            ContainerPlan::build(&widened, &default_key).is_err(),
            "defaults replaced",
        )
    }

    #[test]
    fn workdir_stays_below_the_workspace() -> TestResult {
        let ok = request(Profile::Hermetic)?.with_workdir("crates/x")?;
        let plan = ContainerPlan::build(&config()?, &ok)?;
        ensure(
            plan.create_args()
                .contains(&"--workdir=/workspace/crates/x".to_owned()),
            "relative",
        )?;
        for bad in ["/etc", "../x", "a/../b", "a:b", ""] {
            ensure(request(Profile::Hermetic)?.with_workdir(bad).is_err(), bad)?;
        }
        Ok(())
    }

    #[test]
    fn extra_mounts_follow_the_profile() -> TestResult {
        let rw = Mount::bind(&host("/srv/data")?, "/data", false)?;
        let ro = Mount::bind(&host("/srv/ref")?, "/mnt/ref", true)?;
        let cfg = config()?.with_mount(rw)?.with_mount(ro)?;
        ensure(
            ContainerPlan::build(&cfg, &request(Profile::Hermetic)?).is_err(),
            "rw extra mount in hermetic",
        )?;
        let plan = ContainerPlan::build(&cfg, &request(Profile::Build)?)?;
        ensure(
            plan.create_args().contains(
                &"--mount=type=bind,src=/srv/data,dst=/data,bind-nonrecursive".to_owned(),
            ),
            "rw in build",
        )?;
        let clash = Mount::bind(&host("/srv/other")?, "/workspace", true)?;
        ensure(
            config()?.with_mount(clash).is_err(),
            "workspace destination",
        )?;
        let dup1 = Mount::bind(&host("/srv/a")?, "/data", true)?;
        let dup2 = Mount::bind(&host("/srv/b")?, "/data", true)?;
        ensure(
            config()?.with_mount(dup1)?.with_mount(dup2).is_err(),
            "duplicate destination",
        )
    }

    #[test]
    fn config_rejects_bad_values() -> TestResult {
        ensure(
            RunConfig::new("/usr/bin/docker", &ws()?, "r1", "o").is_err(),
            "not podman",
        )?;
        ensure(
            RunConfig::new("podman", &ws()?, "r1", "o").is_err(),
            "relative executable",
        )?;
        ensure(
            host("srv/ws").is_err(),
            "a relative workspace cannot be constructed",
        )?;
        ensure(
            RunConfig::new("/usr/bin/podman", &ws()?, "R 1", "o").is_err(),
            "run id",
        )?;
        ensure(
            RunConfig::new("/usr/bin/podman", &ws()?, "r1", "o p").is_err(),
            "owner",
        )
    }

    #[test]
    fn a_workspace_in_a_denied_tree_cannot_be_constructed() -> TestResult {
        for dir in ["/", "/etc/app", "/run/user/1000", "/home/u/.ssh/keys"] {
            ensure(host(dir).is_err(), dir)?;
        }
        Ok(())
    }

    #[test]
    fn commands_are_bounded() -> TestResult {
        let img = image()?;
        ensure(
            RunRequest::new(img.clone(), Profile::Hermetic, vec![]).is_err(),
            "empty",
        )?;
        ensure(
            RunRequest::new(img.clone(), Profile::Hermetic, cmd(&[""])).is_err(),
            "empty program",
        )?;
        ensure(
            RunRequest::new(img.clone(), Profile::Hermetic, cmd(&["a\0b"])).is_err(),
            "nul",
        )?;
        ensure(
            RunRequest::new(img.clone(), Profile::Hermetic, vec!["x".to_owned(); 257]).is_err(),
            "too many",
        )?;
        ensure(
            RunRequest::new(img, Profile::Hermetic, vec!["x".repeat(8193)]).is_err(),
            "too long",
        )
    }

    #[test]
    fn approval_text_changes_with_every_grant_relevant_input() -> TestResult {
        let base = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        let same = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        ensure(base.approval_text() == same.approval_text(), "stable")?;
        let other_cmd = RunRequest::new(image()?, Profile::Hermetic, cmd(&["cargo", "test"]))?;
        let other_img = RunRequest::new(
            ImageRef::parse(&format!("docker.io/library/rust@sha256:{}", "f".repeat(64)))?,
            Profile::Hermetic,
            cmd(&["cargo", "check"]),
        )?;
        let with_env = request(Profile::Hermetic)?.with_env("CI", "1")?;
        let with_dir = request(Profile::Hermetic)?.with_workdir("x")?;
        let shorter = request(Profile::Hermetic)?.with_timeout_s(10);
        for (label, req) in [
            ("command", other_cmd),
            ("image", other_img),
            ("env", with_env),
            ("workdir", with_dir),
            ("timeout", shorter),
            ("profile", request(Profile::Build)?),
        ] {
            let plan = ContainerPlan::build(&config()?, &req)?;
            ensure(plan.approval_text() != base.approval_text(), label)?;
        }
        // A remote connection would change the text too, but it is refused
        // while binds are local only (see the remote test).
        Ok(())
    }

    #[test]
    fn approval_text_does_not_contain_env_values() -> TestResult {
        let req = request(Profile::Hermetic)?.with_env("CI", "hunter2")?;
        let plan = ContainerPlan::build(&config()?, &req)?;
        ensure(
            !plan.approval_text().contains("hunter2"),
            "no values in approval",
        )
    }

    fn cid() -> Result<ContainerId, ContainerPolicyError> {
        ContainerId::parse(&"ab12".repeat(16))
    }

    /// Runs `body` with a plan over a real temporary workspace (revalidation
    /// needs a directory that exists), and removes it afterwards.
    fn with_real_plan(
        run_id: &str,
        body: impl FnOnce(&ContainerPlan, &std::path::Path) -> TestResult,
    ) -> TestResult {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("harw-plan-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(base.join("ws"))?;
        let outcome = (|| -> TestResult {
            let real = HostPath::canonicalize(&base.join("ws").to_string_lossy())?;
            let cfg = RunConfig::new("/usr/bin/podman", &real, run_id, "ses1")?;
            let plan = ContainerPlan::build(&cfg, &request(Profile::Hermetic)?)?;
            body(&plan, &base)
        })();
        let _ = std::fs::remove_dir_all(&base);
        outcome
    }

    #[test]
    fn the_lifecycle_is_create_inspect_start_with_no_run() -> TestResult {
        with_real_plan("life1", |plan, _| {
            ensure(!plan.create_args().iter().any(|a| a == "run"), "no run")?;
            let id = cid()?;
            let token = plan
                .authorize_start(&id, &id_facts(plan, &id))
                .map_err(|_| crate::test_support::TestError::Unexpected("authorize".to_owned()))?;
            // A remote engine would put `--connection` first; the stage
            // vectors follow the plan's connection.
            let mut remote = plan.clone();
            remote.connection = Some("pi".to_owned());
            for (stage, verb) in [
                (Stage::Inspect(&id), "inspect"),
                (Stage::Start(&token), "start"),
                (Stage::Remove(&id), "rm"),
            ] {
                let args = remote.stage_args(stage)?;
                ensure(args[0] == "--connection=pi", "connection first")?;
                ensure(args[1] == verb, verb)?;
                ensure(
                    args[args.len() - 2] == "--" && args[args.len() - 1] == id.as_str(),
                    "the id follows the separator",
                )?;
                ensure(
                    !args.iter().any(|a| a == plan.container_name()),
                    "the mutable name is never used after create",
                )?;
            }
            ensure(
                plan.stage_args(Stage::Start(&token))?
                    .iter()
                    .any(|a| a == "--attach"),
                "output is attached",
            )
        })
    }

    /// Facts that match `plan` and report `id`.
    fn id_facts(plan: &ContainerPlan, id: &ContainerId) -> InspectFacts {
        let mut facts = good_facts(plan);
        facts.id = Some(id.as_str().to_owned());
        facts
    }

    #[test]
    fn start_needs_the_token_and_the_token_needs_everything_to_hold() -> TestResult {
        with_real_plan("auth1", |plan, base| {
            let id = cid()?;
            // Everything holds: a token is issued, for this id.
            let token = plan
                .authorize_start(&id, &id_facts(plan, &id))
                .map_err(|_| crate::test_support::TestError::Unexpected("authorize".to_owned()))?;
            ensure(token.id() == &id, "the token names the verified container")?;

            // The engine did not enforce the network: no token.
            let mut weak = id_facts(plan, &id);
            weak.network_mode = Some("host".to_owned());
            ensure(
                matches!(
                    plan.authorize_start(&id, &weak),
                    Err(StartRefusal::NotEnforced(_))
                ),
                "an unenforced restriction",
            )?;

            // Another container behind the name: no token.
            let mut other = id_facts(plan, &id);
            other.id = Some("f".repeat(64));
            ensure(
                matches!(
                    plan.authorize_start(&id, &other),
                    Err(StartRefusal::NotEnforced(_))
                ),
                "the identity is not the created container",
            )?;

            // Nothing reported: no token (unknown is not enforced).
            ensure(
                matches!(
                    plan.authorize_start(&id, &InspectFacts::default()),
                    Err(StartRefusal::NotEnforced(_))
                ),
                "unreported facts",
            )?;

            // The source was swapped after the plan was built: no token.
            std::fs::rename(base.join("ws"), base.join("moved"))?;
            std::os::unix::fs::symlink("/run", base.join("ws"))?;
            ensure(
                matches!(
                    plan.authorize_start(&id, &id_facts(plan, &id)),
                    Err(StartRefusal::Sources(_))
                ),
                "a swapped bind source",
            )
        })
    }

    #[test]
    fn a_token_belongs_to_one_plan() -> TestResult {
        let mut stolen: Option<VerifiedContainer> = None;
        with_real_plan("plan-a", |plan, _| {
            let id = cid()?;
            stolen = plan.authorize_start(&id, &id_facts(plan, &id)).ok();
            ensure(stolen.is_some(), "plan A authorized its container")
        })?;
        let token = stolen
            .ok_or_else(|| crate::test_support::TestError::Unexpected("no token".to_owned()))?;
        with_real_plan("plan-b", |plan, _| {
            ensure(
                plan.stage_args(Stage::Start(&token))
                    == Err(ContainerPolicyError::NotVerifiedForThisPlan),
                "another plan refuses the token",
            )
        })
    }

    #[test]
    fn revalidating_the_sources_catches_a_swap_after_the_plan_was_built() -> TestResult {
        use std::os::unix::fs::symlink;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let base = std::env::temp_dir().join(format!("harw-plan-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(base.join("ws"))?;
        let outcome = (|| -> TestResult {
            let real = HostPath::canonicalize(&base.join("ws").to_string_lossy())?;
            let cfg = RunConfig::new("/usr/bin/podman", &real, "r1", "ses1")?;
            let plan = ContainerPlan::build(&cfg, &request(Profile::Hermetic)?)?;
            ensure(plan.revalidate_sources().is_ok(), "unchanged before create")?;
            std::fs::rename(base.join("ws"), base.join("moved"))?;
            symlink("/run", base.join("ws"))?;
            ensure(
                plan.revalidate_sources().is_err(),
                "swapped for a symlink before start",
            )
        })();
        let _ = std::fs::remove_dir_all(&base);
        outcome
    }

    #[test]
    fn only_the_created_container_passes_the_identity_check() -> TestResult {
        let plan = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        let id = cid()?;
        let mut facts = good_facts(&plan);
        facts.id = Some(id.as_str().to_owned());
        ensure(plan.verify(&id, &facts).all_enforced(), "same id")?;
        facts.id = Some("f".repeat(64));
        let swapped = plan.verify(&id, &facts);
        ensure(
            swapped.get(Dimension::Identity) == Some(Enforcement::NotEnforced),
            "another container behind the same name",
        )?;
        ensure(!swapped.all_enforced(), "so it is not started")?;
        facts.id = None;
        ensure(
            plan.verify(&id, &facts).get(Dimension::Identity) == Some(Enforcement::Unverifiable),
            "not reported",
        )
    }

    #[test]
    fn a_program_name_cannot_forge_approval_fields() -> TestResult {
        let req = RunRequest::new(
            image()?,
            Profile::Hermetic,
            cmd(&["x\nnetwork=host\ntoken=s3cr3t"]),
        )?;
        let plan = ContainerPlan::build(&config()?, &req)?;
        ensure(!plan.approval_text().contains("s3cr3t"), "no raw program")?;
        ensure(
            plan.approval_text().matches("network=").count() == 1,
            "no injected field",
        )
    }

    #[test]
    fn a_changed_environment_value_invalidates_the_grant_without_showing_it() -> TestResult {
        let with = |value: &str| -> Result<ContainerPlan, ContainerPolicyError> {
            ContainerPlan::build(
                &config()?,
                &request(Profile::Hermetic)?.with_env("CI", value)?,
            )
        };
        let a = with("hunter2")?;
        let b = with("hunter3")?;
        ensure(!a.approval_text().contains("hunter2"), "value not shown")?;
        ensure(
            a.approval_text() != b.approval_text(),
            "a changed value changes the grant",
        )?;
        ensure(
            a.approval_text() == with("hunter2")?.approval_text(),
            "stable for the same value",
        )
    }

    #[test]
    fn approval_text_hides_command_arguments_but_binds_them() -> TestResult {
        let secret = "Authorization: Bearer s3cr3t-token";
        let make = |last: &str| -> Result<ContainerPlan, ContainerPolicyError> {
            let req = RunRequest::new(
                image()?,
                Profile::Hermetic,
                cmd(&["curl", "-H", secret, last]),
            )?;
            ContainerPlan::build(&config()?, &req)
        };
        let a = make("https://example.test/a")?;
        let b = make("https://example.test/b")?;
        ensure(!a.approval_text().contains("s3cr3t"), "secret not shown")?;
        ensure(!a.approval_text().contains("example.test"), "no arguments")?;
        ensure(
            !a.approval_text().contains("curl"),
            "not even the program is shown",
        )?;
        ensure(a.approval_text().contains("argc=4"), "argument count")?;
        ensure(
            a.approval_text() != b.approval_text(),
            "a changed argument invalidates the approval",
        )
    }

    /// Facts of a container that matches `plan`, but without an id.
    fn good_facts(plan: &ContainerPlan) -> InspectFacts {
        InspectFacts {
            id: None,
            privileged: Some(false),
            cap_add: Some(vec![]),
            cap_drop: Some(vec!["all".to_owned()]),
            network_mode: Some("none".to_owned()),
            read_only_rootfs: Some(true),
            security_opt: Some(vec!["no-new-privileges".to_owned()]),
            memory_bytes: Some(plan.expected().memory_bytes),
            memory_swap_bytes: Some(plan.expected().memory_bytes),
            effective_caps: Some(vec![]),
            pids_limit: Some(plan.expected().pids_limit),
            mounts: Some(
                plan.expected()
                    .mounts
                    .iter()
                    .map(|m| match m.kind {
                        MountKind::Bind => ObservedMount {
                            kind: "bind".to_owned(),
                            name: None,
                            source: Some(m.source.clone()),
                            destination: m.destination.clone(),
                            rw: !m.read_only,
                        },
                        MountKind::Volume => ObservedMount {
                            kind: "volume".to_owned(),
                            name: Some(m.source.clone()),
                            source: Some("/var/lib/volumes/x/_data".to_owned()),
                            destination: m.destination.clone(),
                            rw: !m.read_only,
                        },
                    })
                    .collect(),
            ),
            timeout_s: Some(plan.expected().timeout_s),
        }
    }

    #[test]
    fn expected_matches_the_profile_and_round_trips_through_readback() -> TestResult {
        let plan = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        ensure(plan.expected().memory_bytes == 1024 * 1024 * 1024, "memory")?;
        ensure(plan.expected().pids_limit == 256, "pids")?;
        ensure(
            plan.expected().mounts.iter().all(|m| m.read_only),
            "hermetic: every mount is read-only",
        )?;
        ensure(
            verify(plan.expected(), &good_facts(&plan)).all_enforced(),
            "enforced",
        )
    }

    #[test]
    fn the_command_environment_is_built_from_the_allowlist() -> TestResult {
        let plan = ContainerPlan::build(&config()?, &request(Profile::Hermetic)?)?;
        let offered = |name: &str| match name {
            "HOME" => Some("/home/u".to_owned()),
            "CONTAINER_HOST" => Some("ssh://evil/run/podman.sock".to_owned()),
            "DOCKER_HOST" => Some("tcp://evil:2375".to_owned()),
            "SSH_AUTH_SOCK" => Some("/tmp/agent".to_owned()),
            _ => None,
        };
        let command = plan.to_command(Stage::Create, &offered)?;
        ensure(command.get_program() == "/usr/bin/podman", "program")?;
        ensure(
            command.get_args().count() == plan.create_args().len(),
            "args",
        )?;
        let names: Vec<String> = command
            .get_envs()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        ensure(names.iter().any(|n| n == "HOME"), "HOME passed")?;
        ensure(
            !names
                .iter()
                .any(|n| n == "CONTAINER_HOST" || n == "DOCKER_HOST"),
            "redirecting variables never reach the engine",
        )?;
        ensure(
            !names.iter().any(|n| n == "SSH_AUTH_SOCK"),
            "no ssh agent for a local engine",
        )?;
        let mut remote = plan.clone();
        remote.connection = Some("pi".to_owned());
        let command = remote.to_command(Stage::Inspect(&cid()?), &offered)?;
        ensure(
            command
                .get_envs()
                .any(|(k, _)| k.to_string_lossy() == "SSH_AUTH_SOCK"),
            "a remote connection may use the ssh agent",
        )
    }
}
