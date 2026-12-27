//! Opens the in-process (on-device) harw session host as a [`Backend`].

use std::{path::PathBuf, sync::Arc};

use crate::{MobileError, PlatformKeystore, backend::Backend};

/// Client label announced to the on-device host in the hello.
#[cfg_attr(not(feature = "local-host"), allow(dead_code))]
pub(crate) const LOCAL_CLIENT_LABEL: &str = "harw-android-local";

/// Error detail of builds without the on-device host.
pub(crate) const LOCAL_HOST_UNAVAILABLE: &str = "the on-device host is not available in this build";

#[cfg(feature = "local-host")]
static LOCAL_INFERENCE: std::sync::LazyLock<harw_llama::LocalInferenceControl> =
    std::sync::LazyLock::new(|| {
        let control = harw_llama::LocalInferenceControl::default();
        let _ = control
            .set_image_concurrency(crate::local_vision::DEFAULT_LOCAL_VISION_CONCURRENCY as u8);
        control
    });

/// Model loads (including host reopen) cannot overtake a local vision batch
/// while its worker or cancellation cleanup still owns the device model.
#[cfg(feature = "local-host")]
static LOCAL_MODEL_LIFECYCLE: std::sync::LazyLock<Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(())));

#[cfg(feature = "local-host")]
async fn load_model<R: Send + 'static>(
    load: impl FnOnce() -> R + Send + 'static,
) -> Result<R, tokio::task::JoinError> {
    let fence = Arc::clone(&LOCAL_MODEL_LIFECYCLE).lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _fence = fence;
        load()
    })
    .await
}

/// Change the on-device cap for new inference calls without reloading a model.
/// Invalid values or builds without a local host return false.
#[uniffi::export]
pub fn set_local_image_concurrency(count: u8) -> bool {
    #[cfg(feature = "local-host")]
    {
        LOCAL_INFERENCE.set_image_concurrency(count)
    }
    #[cfg(not(feature = "local-host"))]
    {
        let _ = count;
        false
    }
}

/// Builds without the `local-host` feature have no on-device host.
#[cfg(not(feature = "local-host"))]
pub(crate) async fn open_local(
    files_dir: PathBuf,
    keystore: Arc<dyn PlatformKeystore>,
    features: Vec<String>,
    device: crate::device_tools::DeviceHandles,
    hosts: Arc<crate::host_tools::HostToolsHub>,
) -> Result<Backend, MobileError> {
    let _ = (files_dir, keystore, features, device, hosts);
    Err(MobileError::Session {
        detail: LOCAL_HOST_UNAVAILABLE.into(),
    })
}

#[cfg(feature = "local-host")]
fn host_task_failed() -> MobileError {
    MobileError::Internal {
        detail: "on-device host task failed".into(),
    }
}

/// Opens the app home, builds the model of the active route and starts the host.
#[cfg(feature = "local-host")]
pub(crate) async fn open_local(
    files_dir: PathBuf,
    keystore: Arc<dyn PlatformKeystore>,
    features: Vec<String>,
    device: crate::device_tools::DeviceHandles,
    hosts: Arc<crate::host_tools::HostToolsHub>,
) -> Result<Backend, MobileError> {
    use crate::home::AppHome;

    let home = AppHome::open(&files_dir)?;
    crate::providers::migrate_guessed_windows(&home);
    home.install_process_home()?;
    open_local_home(home, keystore, features, device, hosts).await
}

#[cfg(feature = "local-host")]
async fn open_local_home(
    home: crate::home::AppHome,
    keystore: Arc<dyn PlatformKeystore>,
    features: Vec<String>,
    device: crate::device_tools::DeviceHandles,
    hosts: Arc<crate::host_tools::HostToolsHub>,
) -> Result<Backend, MobileError> {
    use crate::providers::ProviderStore;

    let store = ProviderStore::from_parts(home.clone(), keystore);
    let resolver = store.resolver().clone();
    let model_home = home.clone();
    let selection = home.active_route()?;
    let fingerprint = projector_fingerprint(&home, selection.as_ref());
    let revision = provider_revision(&home, selection.as_ref());
    let resolver_for_build = resolver.clone();
    let selected = selection.clone();
    let built = load_model(move || {
        build_selected_model(&model_home, &resolver_for_build, selected.as_ref())
    })
    .await
    .map_err(|_| host_task_failed())?;
    let current = match built {
        Ok(provider) => (
            ModelCacheKey::Route(selection),
            fingerprint,
            revision,
            provider,
        ),
        // A removed model or unavailable credential must not hide local
        // transcripts or block selection of a working per-chat model.
        // The next turn loads exactly its selected route and reports its own
        // provider error if that route is still unavailable.
        Err(_) => unloaded_chat_provider(),
    };
    // The host keeps this wrapper for its whole life: a later provider/model
    // activation is picked up by the next turn (see `SwitchingModel`).
    let model = Arc::new(SwitchingModel {
        home: home.clone(),
        baseline_persona: crate::uia::effective_session_persona(&home, None)?,
        resolver,
        current: tokio::sync::Mutex::new(current),
        agent_roots: std::sync::OnceLock::new(),
        agents_seen: std::sync::Mutex::default(),
    });
    // The device tools follow the profile switch (off by default for the on-device model).
    let (shell, files) = device;
    let mut contributors: Vec<Arc<dyn harw_local_host::ext::AssemblyContributor>> = Vec::new();
    if (shell.is_some() || files.is_some()) && home.device_tools_enabled()? {
        contributors.push(Arc::new(crate::device_tools::DeviceToolsContributor::new(
            shell, files,
        )));
    }
    // Always: while its switch is off, the reading tools say where it is.
    #[cfg(unix)]
    contributors.push(Arc::new(crate::host_tools::HostToolsContributor::new(
        hosts,
        home.clone(),
    )));
    #[cfg(not(unix))]
    drop(hosts);
    remember_uia_runtime(&model);
    // A phone model has a small context window, so every chat sees a lean set.
    // The host decides this once for all chats, whatever model each one uses;
    // the lean on-device GGUF drops the tool list itself.
    let surface = harw_local_host::ToolSurface {
        allow: LEAN_TOOLS.iter().map(|name| (*name).to_owned()).collect(),
    };
    let host_provider: Arc<dyn harw_core::ModelProvider> = model.clone();
    let mut backend = open_local_with_tools(
        home,
        host_provider,
        features,
        contributors,
        Some(surface),
        Some(Arc::clone(&model)),
    )
    .await?;
    backend.hybrid_model = Some(model);
    Ok(backend)
}

#[cfg(feature = "local-host")]
static UIA_RUNTIME: std::sync::Mutex<Option<std::sync::Weak<SwitchingModel>>> =
    std::sync::Mutex::new(None);

#[cfg(feature = "local-host")]
fn remember_uia_runtime(model: &Arc<SwitchingModel>) {
    if let Ok(mut slot) = UIA_RUNTIME.lock() {
        *slot = Some(Arc::downgrade(model));
    }
}

#[cfg(feature = "local-host")]
pub(crate) fn uia_runtime_for(files: &std::path::Path) -> Option<Arc<SwitchingModel>> {
    let model = UIA_RUNTIME.lock().ok()?.as_ref()?.upgrade()?;
    matches_uia_home(&model.home, files).then_some(model)
}

#[cfg(feature = "local-host")]
fn matches_uia_home(home: &crate::home::AppHome, files: &std::path::Path) -> bool {
    if home.files_dir() != files {
        return false;
    }
    let selection = harw_home::active_profile_name(home.home());
    harw_home::profile_dir(home.home(), &selection)
        .ok()
        .as_deref()
        == Some(home.profile_dir())
}

/// Model provider of the on-device host that follows the active selection.
///
/// The host builds its model once; without this wrapper a provider activated
/// later (another route, or the on-device GGUF) would not reach the running
/// host. Before every turn the wrapper compares the active route and model of
/// the app home with the one it was built for and rebuilds on a change.
/// A chat's own model wins, then the model of its UIA, both from the profile's
/// assignments; the request's model IDs are cleared only after choosing the
/// concrete route. A child agent always uses the model of its chat.
#[cfg(feature = "local-host")]
pub(crate) struct SwitchingModel {
    home: crate::home::AppHome,
    baseline_persona: Option<String>,
    resolver: crate::secrets::KeystoreSecretResolver,
    current: tokio::sync::Mutex<ProviderCache>,
    /// Finds the chat a child agent works for; set once the host is open.
    /// It holds nothing of the host alive.
    agent_roots: std::sync::OnceLock<harw_local_host::AgentRootLookup>,
    /// Ids once seen as child agents, so one whose chat is gone is never taken
    /// for a chat of its own.
    agents_seen: std::sync::Mutex<std::collections::HashSet<harw_types::SessionId>>,
}

/// Refusal of agents in a chat whose model runs on the device.
#[cfg(feature = "local-host")]
pub(crate) const ON_DEVICE_AGENTS: &str = "the on-device model cannot run agents";

#[cfg(feature = "local-host")]
const AGENT_WITHOUT_CHAT: &str = "the chat of this agent is no longer available";

/// What one request uses, read once before it is sent.
#[cfg(feature = "local-host")]
struct TurnChoice {
    /// The chat that decides; for a child agent the one it works for.
    chat: Option<harw_types::SessionId>,
    /// A child agent asks.
    agent: bool,
    setup: crate::uia::ChatTurnSetup,
    selection: Option<(String, String)>,
}

#[cfg(feature = "local-host")]
type ProviderCache = (
    ModelCacheKey,
    Option<ProjectorFingerprint>,
    Option<ProviderRevision>,
    CachedProvider,
);

#[cfg(feature = "local-host")]
#[derive(PartialEq, Eq)]
enum ModelCacheKey {
    Route(Option<(String, String)>),
    LocalAssistant(String, VisionFileFingerprint),
    #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
    PrivateAssistantVision(String, VisionFiles),
}

#[cfg(feature = "local-host")]
#[derive(Clone)]
enum CachedProvider {
    Api(Arc<dyn harw_core::ModelProvider>),
    Unavailable,
    Local {
        model: Arc<harw_llama::LocalGgufProvider>,
        vision_files: Option<VisionFiles>,
        loaded_revision: u64,
    },
}

#[cfg(feature = "local-host")]
impl CachedProvider {
    fn for_chat(&self) -> Arc<dyn harw_core::ModelProvider> {
        match self {
            Self::Api(model) => Arc::clone(model),
            Self::Unavailable => Arc::new(NoModel),
            Self::Local { model, .. } => model.clone(),
        }
    }
}

#[cfg(feature = "local-host")]
#[derive(Clone, PartialEq, Eq)]
struct VisionFiles {
    model: VisionFileFingerprint,
    projector: VisionFileFingerprint,
}

/// Exactly one admitted model of a private text turn.
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
pub(crate) enum PinnedRoomModel {
    Local(Arc<dyn harw_core::ModelProvider>),
    Api(Box<crate::uia_room::RoomApiModel>),
}

/// A concrete non-lean private GGUF/projector pair, prepared while its
/// caller is foreground-authorized. Owns only the exact local engine/path
/// identity and the remapping fence; no host, route resolver or vault.
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
pub(crate) struct PinnedPrivateAssistantVision {
    selected: (String, VisionFiles),
    explicit_model: bool,
    home: crate::home::AppHome,
    model: Arc<harw_llama::LocalGgufProvider>,
    _mapping: tokio::sync::OwnedMutexGuard<()>,
}

#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
impl PinnedPrivateAssistantVision {
    pub(crate) fn is_current(&self) -> bool {
        private_assistant_vision_selection(
            &self.home,
            self.explicit_model.then_some(self.selected.0.as_str()),
        )
        .as_ref()
            == Some(&self.selected)
    }

    pub(crate) async fn describe_library_image(
        self,
        image: Arc<[u8]>,
        cancel: &harw_types::cancel::CancelToken,
        on_result: &(dyn Fn(harw_llama::LocalImageDescription) + Send + Sync),
    ) -> Result<(), harw_core::ModelError> {
        if !self.is_current() || cancel.is_cancelled() {
            return Err(harw_core::ModelError::Cancelled);
        }
        let result = self
            .model
            .describe_selected_images(vec![(1, image)], cancel, on_result)
            .await;
        LOCAL_INFERENCE.wait_idle().await;
        if !self.is_current() || cancel.is_cancelled() {
            return Err(harw_core::ModelError::Cancelled);
        }
        result
    }

    /// Consume the pin. Dispatch cannot load/reselect an engine or fall back
    /// to HTTP or captions. Await native completion before dropping the fence.
    pub(crate) async fn respond(
        self,
        request: harw_core::ModelRequest,
        jpeg: impl AsRef<[u8]> + Send + 'static,
        first_output: impl FnOnce() + Send + 'static,
    ) -> Result<harw_core::ModelResponse, crate::uia_room::PrivateVisionError> {
        use crate::uia_room::PrivateVisionError::{Cancelled, Incomplete, Inference, Model};
        let cancel = request.cancel.clone().ok_or(Cancelled)?;
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        if !self.is_current() {
            return Err(Model);
        }
        let result = self
            .model
            .respond_with_private_image_observed(request, jpeg, first_output)
            .await;
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        if !self.is_current() {
            return Err(Model);
        }
        result.map_err(|error| match error {
            harw_core::ModelError::Cancelled => Cancelled,
            harw_core::ModelError::ContextLength { .. } => Incomplete,
            _ => Inference,
        })
    }
}

/// Exact files of the active local profile and explicitly selected GGUF.
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
fn private_assistant_vision_selection(
    home: &crate::home::AppHome,
    model: Option<&str>,
) -> Option<(String, VisionFiles)> {
    let active = harw_home::active_profile_name(home.home());
    if harw_home::profile_dir(home.home(), &active).ok().as_deref() != Some(home.profile_dir()) {
        return None;
    }
    let id = match model {
        Some(id) => id.to_owned(),
        None => home.active_local_model().ok()??,
    };
    let dir = home.local_models_dir()?;
    let projector = crate::models::vision_path_in(std::path::Path::new(&dir), &id)?;
    let model = crate::models::model_path(dir, id.clone()).ok()?;
    Some((id, vision_files(&model, Some(&projector))?))
}

#[cfg(feature = "local-host")]
#[derive(Clone, PartialEq, Eq)]
struct VisionFileFingerprint {
    path: String,
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    file_identity: (u64, u64, i64, i64),
}

#[cfg(feature = "local-host")]
fn vision_file_fingerprint(path: &str) -> Option<VisionFileFingerprint> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(VisionFileFingerprint {
        path: path.to_owned(),
        length: meta.len(),
        modified: meta.modified().ok()?,
        #[cfg(unix)]
        file_identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
    })
}

#[cfg(feature = "local-host")]
fn vision_files(path: &str, projector: Option<&str>) -> Option<VisionFiles> {
    Some(VisionFiles {
        model: vision_file_fingerprint(path)?,
        projector: vision_file_fingerprint(projector?)?,
    })
}

#[cfg(feature = "local-host")]
static MODEL_REVISIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Path, size and modification time of the projector of the active on-device
/// model; a changed value means the model must be reloaded (the add-on was
/// downloaded or replaced after the model was loaded without it).
#[cfg(feature = "local-host")]
type ProjectorFingerprint = (String, u64, Option<std::time::SystemTime>);

#[cfg(feature = "local-host")]
fn projector_fingerprint(
    home: &crate::home::AppHome,
    selection: Option<&(String, String)>,
) -> Option<ProjectorFingerprint> {
    let (provider, model_id) = selection?;
    if provider != crate::home::LOCAL_ROUTE_ID {
        return None;
    }
    let dir = home.local_models_dir()?;
    let path = crate::models::vision_path_in(std::path::Path::new(&dir), model_id)?;
    let meta = std::fs::metadata(&path).ok()?;
    Some((path, meta.len(), meta.modified().ok()))
}

#[cfg(feature = "local-host")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProviderRevision {
    route: Option<blake3::Hash>,
    credentials: u64,
}

/// A route edit or an app-keystore update invalidates an online backend.
#[cfg(feature = "local-host")]
pub(crate) fn provider_revision(
    home: &crate::home::AppHome,
    selection: Option<&(String, String)>,
) -> Option<ProviderRevision> {
    use std::io::Read;
    let (provider, _) = selection?;
    if provider == crate::home::LOCAL_ROUTE_ID
        || !provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let path = home.providers_dir().join(format!("{provider}.toml"));
    let route = std::fs::File::open(path).ok().and_then(|file| {
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= 64 * 1024).then(|| blake3::hash(&bytes))
    });
    Some(ProviderRevision {
        route,
        credentials: crate::secrets::route_credential_epoch(),
    })
}

#[cfg(all(test, feature = "local-host"))]
#[test]
fn projector_arrival_and_removal_invalidate_only_the_selected_local_cache()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let home = crate::home::AppHome::open(dir.path())?;
    home.set_local_models_dir(dir.path().to_str().ok_or("model directory")?)?;
    let local = (crate::home::LOCAL_ROUTE_ID.to_owned(), "own-one".to_owned());
    let other = (crate::home::LOCAL_ROUTE_ID.to_owned(), "own-two".to_owned());
    home.set_active_route(&local.0, &local.1)?;
    assert!(projector_fingerprint(&home, Some(&local)).is_none());

    // A provider switch while a projector is in flight must survive its
    // eventual arrival. A per-chat GGUF can still pick it up independently.
    let network = ("custom-provider".to_owned(), "grok-4.6".to_owned());
    home.set_active_route(&network.0, &network.1)?;
    let mapping = dir.path().join(".harw-projectors.json");
    std::fs::write(&mapping, br#"{"own-one":"vision.gguf"}"#)?;
    std::fs::write(dir.path().join("vision.gguf"), b"fixture")?;
    assert!(projector_fingerprint(&home, Some(&local)).is_some());
    assert!(projector_fingerprint(&home, Some(&other)).is_none());
    assert!(projector_fingerprint(&home, Some(&network)).is_none());
    std::fs::remove_file(mapping)?;
    assert!(projector_fingerprint(&home, Some(&local)).is_none());
    assert_eq!(home.active_route()?, Some(network));
    Ok(())
}

#[cfg(all(test, feature = "local-host"))]
#[test]
fn provider_revision_changes_when_only_the_keystore_slot_is_updated()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::secrets::{KeystoreSecretResolver, route_slot, test_support::MemoryKeystore};
    use zeroize::Zeroizing;

    let directory = tempfile::tempdir()?;
    let home = crate::home::AppHome::open(directory.path())?;
    let selection = ("test-provider".to_owned(), "example-model".to_owned());
    let slot = route_slot(&selection.0);
    let route = home.providers_dir().join("test-provider.toml");
    let config = format!("name = 'test-provider'\nauth = 'secrets:{slot}'\n");
    std::fs::write(&route, config.as_bytes())?;
    let settings = KeystoreSecretResolver::new(MemoryKeystore::new());
    settings
        .store(&slot, Zeroizing::new(b"fixture-one".to_vec()))
        .map_err(|error| error.diagnostic())?;
    let before = provider_revision(&home, Some(&selection)).ok_or("missing provider revision")?;

    settings
        .store(&slot, Zeroizing::new(b"fixture-two".to_vec()))
        .map_err(|error| error.diagnostic())?;
    let after = provider_revision(&home, Some(&selection)).ok_or("missing provider revision")?;
    assert_eq!(std::fs::read(route)?, config.as_bytes());
    assert_eq!(before.route, after.route);
    assert_ne!(before, after);

    settings.remove(&slot).map_err(|error| error.diagnostic())?;
    let removed = provider_revision(&home, Some(&selection)).ok_or("missing provider revision")?;
    assert_eq!(after.route, removed.route);
    assert_ne!(after, removed);
    Ok(())
}

#[cfg(feature = "local-host")]
impl SwitchingModel {
    pub(crate) fn home(&self) -> &crate::home::AppHome {
        &self.home
    }

    pub(crate) fn resolver(&self) -> &crate::secrets::KeystoreSecretResolver {
        &self.resolver
    }

    pub(crate) fn hybrid_qwen_id(&self) -> Result<Option<String>, MobileError> {
        if !harw_llama::engine_available() {
            return Ok(None);
        }
        Ok(self
            .home
            .active_local_model()?
            .filter(|id| id.starts_with("qwen3.5-") || id.starts_with("qwen3-")))
    }

    pub(crate) async fn pin_hybrid_qwen(
        &self,
        selected: &str,
    ) -> Result<Arc<dyn harw_core::ModelProvider>, MobileError> {
        let changed = || MobileError::Session {
            detail: "Das gewählte lokale Qwen ist nicht aktiv".into(),
        };
        if self.hybrid_qwen_id()?.as_deref() != Some(selected) {
            return Err(changed());
        }
        let provider = self.provider().await.map_err(|_| changed())?;
        if provider.pinned_provider_id().as_deref() != Some(harw_llama::LOCAL_PROVIDER_ID)
            || provider.pinned_model_id().as_deref() != Some(selected)
        {
            return Err(changed());
        }
        Ok(provider)
    }

    /// Pin the locally selected GGUF without constructing or falling back to
    /// an HTTP provider, even if the profile changes while loading.
    pub(crate) async fn pin_local_assistant_model(
        &self,
        selected: Option<&str>,
    ) -> Result<Arc<dyn harw_core::ModelProvider>, MobileError> {
        let missing = || MobileError::Session {
            detail: "Wähle zuerst ein lokales GGUF-Modell".into(),
        };
        let selected_file = || -> Result<(String, VisionFileFingerprint), MobileError> {
            let id = match selected {
                Some(id) => id.to_owned(),
                None => self.home.active_local_model()?.ok_or_else(missing)?,
            };
            let dir = self.home.local_models_dir().ok_or_else(missing)?;
            let path = crate::models::model_path(dir, id.clone()).map_err(|_| missing())?;
            let file = vision_file_fingerprint(&path).ok_or_else(missing)?;
            Ok((id, file))
        };
        let (id, file) = selected_file()?;
        // The UIA text-only provider is distinct from the coding/vision
        // profile even when it maps the same GGUF.
        let wanted = ModelCacheKey::LocalAssistant(id.clone(), file.clone());
        let mut current = self.current.lock().await;
        if selected_file()? != (id.clone(), file.clone()) {
            return Err(missing());
        }
        if current.0 != wanted || !crate::uia_room::is_pinned_local(&current.3.for_chat(), &id) {
            // No remapping while another chat or Library still owns the old
            // model. Cancellation of a waiting caller does not cancel workers.
            LOCAL_INFERENCE.wait_idle().await;
            if matches!(&current.3, CachedProvider::Local { model, .. } if Arc::strong_count(model) > 1)
            {
                return Err(local_vision_busy());
            }
            *current = unloaded_chat_provider();
            let home = self.home.clone();
            let selected = id.clone();
            let built = load_model(move || build_local_assistant_gguf(&home, &selected))
                .await
                .map_err(|_| missing())??;
            *current = (wanted, None, None, built);
        }
        if selected_file()? != (id.clone(), file)
            || !crate::uia_room::is_pinned_local(&current.3.for_chat(), &id)
        {
            return Err(missing());
        }
        Ok(current.3.for_chat())
    }

    /// The model of one private turn of a phone UIA. An API model gets its own
    /// provider that sends once; the shared chat provider would retry, wait on
    /// rate limits and unload the on-device model.
    #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
    pub(crate) async fn pin_uia_room_model(
        &self,
        choice: &crate::uia::RoomChoice,
    ) -> Result<PinnedRoomModel, crate::uia_room::RoomModelError> {
        use crate::uia::RoomChoice;
        use crate::uia_room::{RoomApiModel, RoomModelError::Unavailable};

        let selected = match choice {
            RoomChoice::ActiveLocal => None,
            RoomChoice::Local(id) => Some(id.as_str()),
            RoomChoice::Api(choice) => {
                let (home, resolver) = (self.home.clone(), self.resolver.clone());
                let choice = choice.clone();
                let built = tokio::task::spawn_blocking(move || {
                    RoomApiModel::build(&home, &resolver, choice)
                })
                .await
                .map_err(|_| Unavailable)??;
                return Ok(PinnedRoomModel::Api(Box::new(built)));
            }
        };
        self.pin_local_assistant_model(selected)
            .await
            .map(PinnedRoomModel::Local)
            .map_err(|_| Unavailable)
    }

    /// Resolve and load only the exact local model/projector. The caller's
    /// native authorization is still live here; model admission is complete
    /// before a durable inference attempt can be created.
    #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
    pub(crate) async fn pin_private_assistant_vision(
        &self,
        cancel: &harw_core::cancel::CancelToken,
        model_id: Option<&str>,
    ) -> Result<PinnedPrivateAssistantVision, crate::uia_room::PrivateVisionError> {
        use crate::uia_room::PrivateVisionError::{Busy, Cancelled, Model};
        use harw_core::ModelProvider as _;

        let selected = private_assistant_vision_selection(&self.home, model_id).ok_or(Model)?;
        let wanted = ModelCacheKey::PrivateAssistantVision(selected.0.clone(), selected.1.clone());
        let mut current = self.current.try_lock().map_err(|_| Busy)?;
        let mut mapping = Arc::clone(&LOCAL_MODEL_LIFECYCLE)
            .try_lock_owned()
            .map_err(|_| Busy)?;
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        let cached_exact = current.0 == wanted
            && matches!(
                &current.3,
                CachedProvider::Local { model, vision_files: Some(files), .. }
                    if files == &selected.1 && model.supports_vision()
            );
        if !cached_exact {
            // Fence out another load or vision worker until this exact native
            // operation finishes. Don't retain two GGUF mappings in the cache.
            LOCAL_INFERENCE.wait_idle().await;
            if cancel.is_cancelled() {
                return Err(Cancelled);
            }
            if matches!(&current.3, CachedProvider::Local { model, .. } if Arc::strong_count(model) > 1)
            {
                return Err(Busy);
            }
            *current = (
                ModelCacheKey::Route(None),
                None,
                None,
                CachedProvider::Unavailable,
            );
            let home = self.home.clone();
            let id = selected.0.clone();
            // Keep remapping exclusion with the blocking loader even if
            // the preparing future is dropped while native GGUF opens.
            let (built, held_mapping) = tokio::task::spawn_blocking(move || {
                let result = build_local_gguf_profile(&home, &id, false, true);
                (result, mapping)
            })
            .await
            .map_err(|_| Model)?;
            mapping = held_mapping;
            let built = built.map_err(|_| Model)?;
            // Do not cache failed/changed projector loads as a valid pin.
            if !matches!(&built, CachedProvider::Local { vision_files: Some(files), .. } if files == &selected.1)
            {
                return Err(Model);
            }
            *current = (wanted, None, None, built);
        }
        if cancel.is_cancelled() {
            return Err(Cancelled);
        }
        if private_assistant_vision_selection(&self.home, model_id).as_ref() != Some(&selected) {
            return Err(Model);
        }
        let CachedProvider::Local {
            model,
            vision_files: Some(files),
            ..
        } = &current.3
        else {
            return Err(Model);
        };
        if files != &selected.1
            || model.pinned_model_id().as_deref() != Some(selected.0.as_str())
            || model.pinned_provider_id().as_deref() != Some(harw_llama::LOCAL_PROVIDER_ID)
            || !model.supports_vision()
        {
            return Err(Model);
        }
        let model = Arc::clone(model);
        drop(current);
        Ok(PinnedPrivateAssistantVision {
            selected,
            explicit_model: model_id.is_some(),
            home: self.home.clone(),
            model,
            _mapping: mapping,
        })
    }

    #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
    pub(crate) fn private_library_vision_models(&self) -> Result<Vec<String>, MobileError> {
        let Some(dir) = self.home.local_models_dir() else {
            return Ok(Vec::new());
        };
        Ok(crate::models::local_models(dir.clone())?
            .into_iter()
            .filter_map(|model| {
                private_assistant_vision_selection(&self.home, Some(&model.id)).map(|(id, _)| id)
            })
            .collect())
    }

    pub(crate) fn session_title_local_choices(
        &self,
    ) -> Result<Vec<crate::SessionTitleLocalChoice>, MobileError> {
        let current = self.current.try_lock().map_err(|_| local_vision_busy())?;
        Ok(self
            .loaded_title_model(&current.0, &current.3)?
            .map(|(_, choice)| choice)
            .into_iter()
            .collect())
    }

    fn loaded_title_model<'a>(
        &self,
        key: &ModelCacheKey,
        cached: &'a CachedProvider,
    ) -> Result<
        Option<(
            &'a harw_llama::LocalGgufProvider,
            crate::SessionTitleLocalChoice,
        )>,
        MobileError,
    > {
        use harw_core::ModelProvider as _;
        let active = harw_home::active_profile_name(self.home.home());
        if harw_home::profile_dir(self.home.home(), &active)
            .ok()
            .as_deref()
            != Some(self.home.profile_dir())
        {
            return Ok(None);
        }
        let Some(id) = self.home.active_local_model()? else {
            return Ok(None);
        };
        let matches_key = match key {
            ModelCacheKey::Route(Some((provider, model))) => {
                provider == crate::home::LOCAL_ROUTE_ID && model == &id
            }
            ModelCacheKey::LocalAssistant(model, _) => model == &id,
            _ => false,
        };
        let CachedProvider::Local {
            model,
            loaded_revision,
            ..
        } = cached
        else {
            return Ok(None);
        };
        if !matches_key
            || model.pinned_provider_id().as_deref() != Some(harw_llama::LOCAL_PROVIDER_ID)
            || model.pinned_model_id().as_deref() != Some(id.as_str())
        {
            return Ok(None);
        }
        Ok(Some((
            model.as_ref(),
            crate::SessionTitleLocalChoice {
                model_id: id,
                loaded_revision: *loaded_revision,
            },
        )))
    }

    pub(crate) async fn generate_pinned_local_title(
        &self,
        choice: &crate::SessionTitleLocalChoice,
        prompt: String,
        cancel: &harw_types::cancel::CancelToken,
    ) -> Result<String, MobileError> {
        use harw_core::ModelProvider as _;
        let current = self.current.try_lock().map_err(|_| local_vision_busy())?;
        let _lifecycle = Arc::clone(&LOCAL_MODEL_LIFECYCLE)
            .try_lock_owned()
            .map_err(|_| local_vision_busy())?;
        let (model, _) = self
            .loaded_title_model(&current.0, &current.3)?
            .filter(|(_, loaded)| loaded == choice)
            .ok_or_else(|| MobileError::Session {
                detail: "Das gewählte lokale Titelmodell ist nicht mehr geladen.".into(),
            })?;
        if cancel.is_cancelled() {
            return Err(MobileError::Disconnected);
        }
        let request = crate::session_title::local_request(prompt, cancel.clone());
        let result = model.respond(request).await;
        LOCAL_INFERENCE.wait_idle().await;
        let output = result.map_err(|_| MobileError::Session {
            detail: "Das lokale Modell hat keinen Titel geliefert.".into(),
        })?;
        if cancel.is_cancelled() {
            return Err(MobileError::Disconnected);
        }
        crate::session_title::complete_response(output)
    }

    /// Explicit Library choices from the current profile. A revision of zero
    /// represents an installed pair, not an assertion that it is loaded.
    pub(crate) fn library_vision_choices(
        &self,
    ) -> Result<Vec<crate::LocalVisionChoice>, MobileError> {
        if !harw_llama::engine_available() {
            return Ok(Vec::new());
        }
        let Some(dir) = self.home.local_models_dir() else {
            return Ok(Vec::new());
        };
        let active = harw_home::active_profile_name(self.home.home());
        if harw_home::profile_dir(self.home.home(), &active)
            .ok()
            .as_deref()
            != Some(self.home.profile_dir())
        {
            return Err(MobileError::Disconnected);
        }
        let loaded = self.local_vision_choices().unwrap_or_default();
        let mut choices = Vec::new();
        for model in crate::models::local_models(dir)?.into_iter().take(256) {
            if self.library_vision_files(&model.id).is_none() {
                continue;
            }
            let choice = loaded
                .iter()
                .find(|choice| choice.model_id == model.id)
                .cloned()
                .unwrap_or(crate::LocalVisionChoice {
                    model_id: model.id,
                    effective_parallelism: 1,
                    loaded_revision: 0,
                });
            choices.push(choice);
        }
        Ok(choices)
    }

    fn library_vision_files(&self, id: &str) -> Option<VisionFiles> {
        let active = harw_home::active_profile_name(self.home.home());
        if harw_home::profile_dir(self.home.home(), &active)
            .ok()
            .as_deref()
            != Some(self.home.profile_dir())
        {
            return None;
        }
        let dir = self.home.local_models_dir()?;
        let projector = crate::models::vision_path_in(std::path::Path::new(&dir), id)?;
        let model = crate::models::model_path(dir, id.to_owned()).ok()?;
        vision_files(&model, Some(&projector))
    }

    /// The remote Library explicitly requests one installed local GGUF. It
    /// does not activate a profile route or access the private vault.
    pub(crate) async fn describe_installed_library_vision(
        &self,
        choice: &crate::LocalVisionChoice,
        images: Vec<(u64, Arc<[u8]>)>,
        cancel: &harw_types::cancel::CancelToken,
        on_result: &(dyn Fn(harw_llama::LocalImageDescription) + Send + Sync),
    ) -> Result<(), MobileError> {
        let unavailable = || MobileError::Session {
            detail: "Das gewählte Vision-Modell ist nicht verfügbar. Bitte Auswahl aktualisieren."
                .into(),
        };
        if choice.loaded_revision != 0 || images.len() != 1 || cancel.is_cancelled() {
            return Err(unavailable());
        }
        let expected = self
            .library_vision_files(&choice.model_id)
            .ok_or_else(unavailable)?;
        let selected = Some((
            crate::home::LOCAL_ROUTE_ID.to_owned(),
            choice.model_id.clone(),
        ));
        let current = self
            .cached_provider_for(selected)
            .await
            .map_err(|_| unavailable())?;
        let _mapping = Arc::clone(&LOCAL_MODEL_LIFECYCLE)
            .try_lock_owned()
            .map_err(|_| local_vision_busy())?;
        let CachedProvider::Local {
            model,
            vision_files: Some(files),
            ..
        } = &current.3
        else {
            return Err(unavailable());
        };
        if files != &expected
            || self.library_vision_files(&choice.model_id).as_ref() != Some(&expected)
            || !model.supports_vision()
            || cancel.is_cancelled()
        {
            return Err(unavailable());
        }
        let result = model
            .describe_selected_images(images, cancel, on_result)
            .await;
        LOCAL_INFERENCE.wait_idle().await;
        if self.library_vision_files(&choice.model_id).as_ref() != Some(&expected)
            || cancel.is_cancelled()
        {
            return Err(unavailable());
        }
        result.map_err(|_| unavailable())
    }

    pub(crate) fn local_vision_choices(
        &self,
    ) -> Result<Vec<crate::LocalVisionChoice>, MobileError> {
        let current = self.current.try_lock().map_err(|_| local_vision_busy())?;
        let Some(model_id) = self.home.active_local_model()? else {
            return Ok(Vec::new());
        };
        Ok(self
            .exact_loaded_vision(&model_id, &current.0, &current.3)
            .map(|(model, loaded_revision)| crate::LocalVisionChoice {
                model_id,
                effective_parallelism: model.effective_image_concurrency() as u8,
                loaded_revision,
            })
            .into_iter()
            .collect())
    }

    fn exact_loaded_vision<'a>(
        &self,
        selected: &str,
        key: &ModelCacheKey,
        entry: &'a CachedProvider,
    ) -> Option<(&'a harw_llama::LocalGgufProvider, u64)> {
        use harw_core::ModelProvider as _;

        let CachedProvider::Local {
            model,
            vision_files: Some(loaded_files),
            loaded_revision,
        } = entry
        else {
            return None;
        };
        let matches_selection = match key {
            ModelCacheKey::Route(Some((provider, id))) => {
                provider == crate::home::LOCAL_ROUTE_ID && id == selected
            }
            #[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
            ModelCacheKey::PrivateAssistantVision(id, files) => {
                id == selected && files == loaded_files
            }
            _ => false,
        };
        if !matches_selection
            || self.home.active_local_model().ok()?.as_deref() != Some(selected)
            || model.pinned_provider_id().as_deref() != Some(harw_llama::LOCAL_PROVIDER_ID)
            || model.pinned_model_id()?.as_str() != selected
            || !model.supports_vision()
        {
            return None;
        }
        let dir = self.home.local_models_dir()?;
        let mmproj = crate::models::vision_path_in(std::path::Path::new(&dir), selected)?;
        let gguf = crate::models::model_path(dir, selected.to_owned()).ok()?;
        (vision_files(&gguf, Some(&mmproj)).as_ref() == Some(loaded_files))
            .then_some((model.as_ref(), *loaded_revision))
    }

    /// Acquire cache and process-wide load exclusion without ever activating or
    /// mapping another model. Even a disconnected or cancelled FFI caller keeps
    /// its supervisor working through the last blocking native worker.
    pub(crate) async fn describe_pinned_local_vision(
        &self,
        choice: &crate::LocalVisionChoice,
        images: Vec<(u64, Arc<[u8]>)>,
        cancel: &harw_types::cancel::CancelToken,
        on_result: &(dyn Fn(harw_llama::LocalImageDescription) + Send + Sync),
    ) -> Result<(), MobileError> {
        let current = self.current.try_lock().map_err(|_| local_vision_busy())?;
        let _lifecycle = Arc::clone(&LOCAL_MODEL_LIFECYCLE)
            .try_lock_owned()
            .map_err(|_| local_vision_busy())?;
        let (model, _) = self.exact_loaded_vision(&choice.model_id, &current.0, &current.3)
            .filter(|(_, revision)| *revision == choice.loaded_revision)
            .ok_or_else(|| MobileError::Session {
            detail: "Das ausgewählte GGUF-Modell oder sein Projektor ist nicht mehr geladen. Bitte Auswahl aktualisieren.".into(),
        })?;
        let result = model
            .describe_selected_images(images, cancel, on_result)
            .await;
        LOCAL_INFERENCE.wait_idle().await;
        match result {
            Ok(()) => Ok(()),
            Err(harw_core::ModelError::Cancelled) => Err(MobileError::Session {
                detail: "Lokale Bildanalyse gestoppt.".into(),
            }),
            Err(_) => Err(MobileError::Session {
                detail: "Lokale Bildanalyse fehlgeschlagen.".into(),
            }),
        }
    }

    /// The chat whose model a session uses, and whether a child agent asks.
    /// `agent`: what the request says about itself, `None` if it says nothing.
    fn chat_of(
        &self,
        session: &harw_types::SessionId,
        agent: Option<bool>,
    ) -> Result<(harw_types::SessionId, bool), harw_core::ModelError> {
        let root = self.agent_roots.get().and_then(|find| find(session));
        let mut seen = self
            .agents_seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match root {
            Some(root) => {
                seen.insert(session.clone());
                Ok((root, true))
            }
            // The lookup also finds nothing for a child whose chat is gone.
            // The default model would send its history to another provider.
            None if agent.unwrap_or_else(|| seen.contains(session)) => {
                seen.insert(session.clone());
                Err(harw_core::ModelError::RequestFailed(
                    AGENT_WITHOUT_CHAT.to_owned(),
                ))
            }
            None => Ok((session.clone(), false)),
        }
    }

    /// Identity, effort and route of one request. A child agent takes the
    /// model and effort of its chat, never the persona.
    fn turn_choice(
        &self,
        session: Option<&harw_types::SessionId>,
        agent: Option<bool>,
    ) -> Result<TurnChoice, harw_core::ModelError> {
        let failed = |e: MobileError| harw_core::ModelError::RequestFailed(e.to_string());
        let (chat, agent) = match session {
            Some(session) => {
                let (chat, agent) = self.chat_of(session, agent)?;
                (Some(chat), agent)
            }
            None => (None, false),
        };
        // One read: a switch during the turn cannot combine the identity
        // of one UIA with the provider of another.
        let setup = match &chat {
            Some(root) if agent => {
                let (model, effort) =
                    crate::uia::chat_model_setup(&self.home, Some(root.as_str()), None)
                        .map_err(failed)?;
                crate::uia::ChatTurnSetup {
                    persona: None,
                    model,
                    effort,
                }
            }
            Some(chat) => crate::uia::chat_turn_setup(&self.home, chat.as_str()).map_err(failed)?,
            None => crate::uia::ChatTurnSetup::default(),
        };
        let selection = resolve_chat_route(&self.home, setup.model.as_deref()).map_err(failed)?;
        // It gets no tools: its text would only look like the result of a job.
        if agent
            && selection
                .as_ref()
                .is_some_and(|(route, _)| route == crate::home::LOCAL_ROUTE_ID)
        {
            return Err(harw_core::ModelError::RequestFailed(
                ON_DEVICE_AGENTS.to_owned(),
            ));
        }
        Ok(TurnChoice {
            chat,
            agent,
            setup,
            selection,
        })
    }

    /// Whether the next answer of a chat comes from the on-device model, which
    /// gets no tools.
    pub(crate) fn chat_runs_on_device(&self, session_id: &str) -> Result<bool, MobileError> {
        let (model, _) = crate::uia::chat_model_setup(&self.home, Some(session_id), None)?;
        let selection = resolve_chat_route(&self.home, model.as_deref())?;
        Ok(selection.is_some_and(|(route, _)| route == crate::home::LOCAL_ROUTE_ID))
    }

    async fn provider(&self) -> Result<Arc<dyn harw_core::ModelProvider>, harw_core::ModelError> {
        let selection = self
            .home
            .active_route()
            .map_err(|e| harw_core::ModelError::RequestFailed(e.to_string()))?;
        Ok(self.cached_provider_for(selection).await?.3.for_chat())
    }

    async fn cached_provider_for(
        &self,
        selection: Option<(String, String)>,
    ) -> Result<tokio::sync::MutexGuard<'_, ProviderCache>, harw_core::ModelError> {
        let failed = |detail: String| harw_core::ModelError::RequestFailed(detail);
        let fingerprint = projector_fingerprint(&self.home, selection.as_ref());
        let revision = provider_revision(&self.home, selection.as_ref());
        let wanted = ModelCacheKey::Route(selection.clone());
        let mut current = self.current.lock().await;
        if current.0 != wanted || current.1 != fingerprint || current.2 != revision {
            // No second large GGUF while an existing pin or worker is alive.
            LOCAL_INFERENCE.wait_idle().await;
            if matches!(&current.3, CachedProvider::Local { model, .. } if Arc::strong_count(model) > 1)
            {
                return Err(failed(
                    "Das lokale Modell wird noch verwendet. Bitte erneut versuchen.".into(),
                ));
            }
            *current = (
                ModelCacheKey::Route(None),
                None,
                None,
                CachedProvider::Unavailable,
            );
            let home = self.home.clone();
            let resolver = self.resolver.clone();
            let built =
                load_model(move || build_selected_model(&home, &resolver, selection.as_ref()))
                    .await
                    .map_err(|_| failed("on-device model switch failed".to_owned()))?
                    .map_err(|e| failed(e.to_string()))?;
            *current = (wanted, fingerprint, revision, built);
        }
        Ok(current)
    }
}

#[cfg(feature = "local-host")]
fn local_vision_busy() -> MobileError {
    MobileError::Busy {
        detail: "Das lokale Modell wird gerade verwendet oder lädt noch.".into(),
    }
}

#[cfg(feature = "local-host")]
impl harw_core::ModelProvider for SwitchingModel {
    fn respond<'a>(&'a self, mut request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            // The summary of a compaction must not speak as the chat's UIA.
            // Everything else stays: it goes to the chat's own route or fails.
            let summary = harw_core::is_compaction_call();
            let session = harw_core::current_session_id();
            // A summary says nothing about itself; see `chat_of`.
            let agent = request
                .identity
                .as_ref()
                .map(|who| who.agent != who.session);
            let TurnChoice {
                chat,
                agent,
                setup,
                selection,
            } = self.turn_choice(session.as_ref(), agent)?;
            let persona = setup.persona.as_deref().filter(|_| !summary);
            if let Some(chosen) = persona {
                request.system_prompt = with_session_persona(
                    &request.system_prompt,
                    chosen,
                    self.baseline_persona.as_deref(),
                );
            }
            let selected = selection.clone();
            let current = self.cached_provider_for(selection).await?;
            request.model_id = None;
            request.provider_id = None;
            request.reasoning_effort = request.reasoning_effort.or(setup.effort);
            // After the core has stored the history: the texts reach only this
            // request. They were picked for the user's message, never for a
            // child agent.
            let memory = match chat.as_ref().filter(|_| !summary && !agent) {
                Some(id) => crate::device_memory::turn::inject(
                    &self.home,
                    id.as_str(),
                    selected.as_ref(),
                    &mut request,
                )?,
                None => None,
            };
            // The destination was read after the provider was built: both must
            // come from the same route file.
            if let Some(memory) = &memory
                && provider_revision(&self.home, selected.as_ref()) != current.2
            {
                return Err(memory.not_sent());
            }
            let response = match &current.3 {
                CachedProvider::Local { model, .. } => {
                    let compact = persona.and_then(crate::uia::compact_chat_persona);
                    // Keep the cache locked until the local inference worker
                    // finishes; another chat may not remap the active GGUF.
                    let direct_vision = chat
                        .as_ref()
                        .map(|id| crate::uia::chat_direct_vision(&self.home, id.as_str()))
                        .transpose()
                        .map_err(|e| harw_core::ModelError::RequestFailed(e.to_string()))?;
                    let response = model
                        .respond_with_chat_options(request, compact, direct_vision)
                        .await;
                    LOCAL_INFERENCE.wait_idle().await;
                    response
                }
                CachedProvider::Unavailable => {
                    harw_core::ModelProvider::respond(&NoModel, request).await
                }
                CachedProvider::Api(model) => {
                    let model = Arc::clone(model);
                    drop(current);
                    model.respond(request).await
                }
            };
            if let Some(memory) = memory {
                memory.finish(&response);
            }
            response
        })
    }

    fn active_model_limits(
        &self,
        session: &harw_types::SessionId,
    ) -> Option<harw_core::ActiveModelLimits> {
        let (chat, _) = self.chat_of(session, None).ok()?;
        let (model, _) =
            crate::uia::chat_model_setup(&self.home, Some(chat.as_str()), None).ok()?;
        // An invalid choice has no limits here; the request itself reports it.
        let (route, model_id) = resolve_chat_route(&self.home, model.as_deref()).ok()??;
        if route != crate::home::LOCAL_ROUTE_ID {
            return crate::providers::route_model_limits(&self.home, &route, &model_id);
        }
        // The session asks before every round, so this never waits for the
        // engine and never loads it. The engine may use less than configured
        // for a smaller model; the round after loading corrects that.
        let loaded = self
            .current
            .try_lock()
            .ok()
            .and_then(|current| match &current.3 {
                CachedProvider::Local { model, .. }
                    if harw_core::ModelProvider::pinned_model_id(model.as_ref()).as_ref()
                        == Some(&model_id) =>
                {
                    Some(model.context_window())
                }
                _ => None,
            });
        let window = loaded.unwrap_or_else(|| local_gguf_config().n_ctx);
        (window > 0).then(|| harw_core::ActiveModelLimits {
            window_tokens: u64::from(window),
            max_output_tokens: None,
            thinking: false,
        })
    }
}

/// Keep the host instructions and apply the chat's current UIA on every turn.
#[cfg(feature = "local-host")]
fn with_session_persona(prompt: &str, chosen: &str, baseline: Option<&str>) -> String {
    let chosen = chosen.trim();
    if chosen.is_empty() || prompt.contains(chosen) {
        return prompt.to_owned();
    }
    let role = format!(
        "## Deine UIA in diesem Chat\n\nDie folgende UIA ist deine Identität in dieser Session. Sprich in ihrer Ich-Form und folge ihren Anweisungen.\n\n{chosen}"
    );
    if let Some(previous) = baseline.map(str::trim).filter(|text| !text.is_empty())
        && prompt.contains(previous)
    {
        return prompt.replacen(previous, &role, 1);
    }
    format!("{prompt}\n\n{role}")
}

#[cfg(all(test, feature = "local-host"))]
#[test]
fn a_session_persona_replaces_the_original_uias_identity_only() {
    let prompt = "Host rules\n\nDu bist Atlas.\n\nWorkspace instructions";
    let changed = with_session_persona(prompt, "Du bist Suri.", Some("Du bist Atlas."));
    assert!(changed.contains("Host rules") && changed.contains("Workspace instructions"));
    assert!(changed.contains("Du bist Suri.") && !changed.contains("Du bist Atlas."));
}

/// Stand-in while the next model loads; never answers.
#[cfg(feature = "local-host")]
struct NoModel;

#[cfg(feature = "local-host")]
fn unloaded_chat_provider() -> ProviderCache {
    (
        ModelCacheKey::Route(None),
        None,
        None,
        CachedProvider::Unavailable,
    )
}

#[cfg(feature = "local-host")]
impl harw_core::ModelProvider for NoModel {
    fn respond<'a>(&'a self, _request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async {
            Err(harw_core::ModelError::RequestFailed(
                "the on-device model is not loaded".to_owned(),
            ))
        })
    }
}

/// Tools a cloud route on the phone keeps visible: the phone UIA's set, reading
/// and answering child agents, the device tools (they only exist when they are
/// mounted) and the owner's hosts (the changing ones only exist with the switch
/// that allows them). The delegation tools are always offered.
#[cfg(feature = "local-host")]
const LEAN_TOOLS: &[&str] = &[
    "fs.read",
    "fs.list",
    "fs.search",
    "fs.glob",
    "fs.grep",
    "fs.write",
    "fs.edit",
    "plan.current",
    "skills.search",
    "skills.load",
    "agent.result",
    "agent.message",
    "device_roots",
    "device_list",
    "device_read",
    "device_write",
    "device_search",
    "termux_run",
    "hosts.list",
    "hosts.find",
    "hosts.read",
    "hosts.edit",
    "hosts.write",
    "hosts.manage",
    "hosts.purge",
    "hosts.copy",
    "hosts.run",
    "hosts.status",
];

/// Validated model of the chat or its UIA, otherwise the current profile
/// default. An invalid choice is an error: falling back would send the text to
/// a provider the user did not choose.
#[cfg(feature = "local-host")]
pub(crate) fn resolve_chat_route(
    home: &crate::home::AppHome,
    model: Option<&str>,
) -> Result<Option<(String, String)>, MobileError> {
    match model {
        Some(selection) => crate::providers::validated_chat_route(home, selection).map(Some),
        None => home.active_route(),
    }
}

/// Build the captured selection without modifying the profile's route.
#[cfg(feature = "local-host")]
fn build_selected_model(
    home: &crate::home::AppHome,
    resolver: &crate::secrets::KeystoreSecretResolver,
    selection: Option<&(String, String)>,
) -> Result<CachedProvider, MobileError> {
    match selection {
        Some((provider, model_id)) if provider == crate::home::LOCAL_ROUTE_ID => {
            build_local_gguf(home, model_id)
        }
        Some(selection) => {
            crate::providers::build_model_provider_for_route(home, resolver, selection)
                .map(CachedProvider::Api)
        }
        None => Ok(CachedProvider::Unavailable),
    }
}

/// Settings of the on-device model: `HARW_LOCAL_N_CTX` sets the context
/// window (default 16384), `HARW_LOCAL_IMAGE_TOKENS` the most tokens one image
/// may cost (default 256; larger reads small text better but is slower),
/// `HARW_LOCAL_LEAN=0` brings back the full host
/// prompt and tool specs (text-only by default).
#[cfg(feature = "local-host")]
fn local_gguf_config() -> harw_llama::LocalGgufConfig {
    let mut config = harw_llama::LocalGgufConfig {
        inference: (*LOCAL_INFERENCE).clone(),
        ..harw_llama::LocalGgufConfig::default()
    };
    if let Some(n) = std::env::var("HARW_LOCAL_N_CTX")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n >= 1024)
    {
        config.n_ctx = n;
    }
    if let Some(n) = std::env::var("HARW_LOCAL_IMAGE_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .filter(|n| (16..=4096).contains(n))
    {
        config.image_max_tokens = n;
    }
    if std::env::var("HARW_LOCAL_LEAN").is_ok_and(|v| v.trim() == "0") {
        config.lean = false;
    }
    config
}

/// Loads the selected GGUF from the model store (memory-mapped, blocking).
#[cfg(feature = "local-host")]
fn build_local_gguf(
    home: &crate::home::AppHome,
    model_id: &str,
) -> Result<CachedProvider, MobileError> {
    build_local_gguf_profile(home, model_id, true, true)
}

#[cfg(feature = "local-host")]
fn build_local_assistant_gguf(
    home: &crate::home::AppHome,
    model_id: &str,
) -> Result<CachedProvider, MobileError> {
    build_local_gguf_profile(home, model_id, false, false)
}

#[cfg(feature = "local-host")]
fn build_local_gguf_profile(
    home: &crate::home::AppHome,
    model_id: &str,
    coding_profile: bool,
    needs_projector: bool,
) -> Result<CachedProvider, MobileError> {
    let session = |detail: String| MobileError::Session { detail };
    if !harw_llama::engine_available() {
        return Err(session(
            "on-device models are not available in this build".to_owned(),
        ));
    }
    let models_dir = home.local_models_dir().ok_or_else(|| {
        session("the on-device model folder is unknown; choose the model again".to_owned())
    })?;
    // Fails unless the file is complete and readable (e.g. deleted since selecting).
    let vision = needs_projector
        .then(|| crate::models::vision_path_in(std::path::Path::new(&models_dir), model_id))
        .flatten();
    if needs_projector && !coding_profile && vision.is_none() {
        return Err(session(
            "the private assistant needs a local vision projector".into(),
        ));
    }
    let path = crate::models::model_path(models_dir, model_id.to_owned())?;
    let before = vision_files(&path, vision.as_deref());
    let mut config = local_gguf_config();
    let has_projector = vision.is_some();
    config.mmproj = vision.as_deref().map(Into::into);
    if !coding_profile {
        // The ordinary lean profile substitutes its own system prompt. The
        // tool-free room must keep its explicit personal-assistant prompt.
        config.lean = false;
    }
    let provider =
        harw_llama::LocalGgufProvider::open(std::path::Path::new(&path), model_id, config)
            .map_err(|e| session(e.to_string()))?;
    if coding_profile {
        crate::models::set_local_vision_status(crate::models::LocalVisionStatus {
            model_id: model_id.to_owned(),
            projector_present: has_projector,
            loaded: provider.supports_vision(),
            error: provider.vision_error().map(str::to_owned),
        });
    }
    let vision_files = before.filter(|checked| {
        provider.supports_vision()
            && vision_files(&path, vision.as_deref()).as_ref() == Some(checked)
    });
    Ok(CachedProvider::Local {
        model: Arc::new(provider),
        vision_files,
        loaded_revision: MODEL_REVISIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    })
}

/// Starts the host over `model` without device tools.
#[cfg(all(test, feature = "local-host"))]
pub(crate) async fn open_local_with_model(
    home: crate::home::AppHome,
    model: Arc<dyn harw_core::ModelProvider>,
    features: Vec<String>,
) -> Result<Backend, MobileError> {
    open_local_with_tools(
        home,
        model,
        features,
        Vec::new(),
        Some(harw_local_host::ToolSurface::default()),
        None,
    )
    .await
}

/// Starts the host over `model` with extra tool contributors, connects as its
/// owner and says hello. `switching` learns which chat a child agent works for.
#[cfg(feature = "local-host")]
async fn open_local_with_tools(
    home: crate::home::AppHome,
    model: Arc<dyn harw_core::ModelProvider>,
    features: Vec<String>,
    contributors: Vec<Arc<dyn harw_local_host::ext::AssemblyContributor>>,
    surface: Option<harw_local_host::ToolSurface>,
    switching: Option<Arc<SwitchingModel>>,
) -> Result<Backend, MobileError> {
    use harw_protocol::{
        SessionPort,
        session_wire::{HelloParams, SESSION_WIRE_MINOR},
    };

    let config = home.local_host_config();
    let projects_root = Some(home.projects_dir());
    #[cfg(feature = "onion")]
    let remote_folder = Some(crate::core::workspace::local_agent_folder());
    #[cfg(not(feature = "onion"))]
    let remote_folder = None;
    let host = tokio::task::spawn_blocking(move || {
        harw_local_host::LocalHost::open_phone_with_remote_folder(
            config,
            model,
            contributors,
            surface,
            projects_root,
            remote_folder,
        )
    })
    .await
    .map_err(|_| host_task_failed())?
    .map_err(|e| MobileError::Internal {
        detail: e.to_string(),
    })?;
    if let Some(model) = &switching {
        let _ = model.agent_roots.set(host.agent_root_lookup());
    }
    let connection = match host.connect_owner() {
        Ok(connection) => connection,
        Err(e) => {
            host.shutdown();
            return Err(MobileError::Internal {
                detail: e.to_string(),
            });
        }
    };
    let hello = SessionPort::hello(
        &connection,
        HelloParams {
            client_label: LOCAL_CLIENT_LABEL.into(),
            wire_minor: SESSION_WIRE_MINOR,
            features,
            requested_caps: None,
        },
    )
    .await;
    let ack = match hello {
        Ok(ack) => ack,
        Err(e) => {
            host.shutdown();
            return Err(MobileError::from(e));
        }
    };
    let mut backend = Backend::local(
        Arc::new(connection),
        ack,
        Box::new(LocalGuard {
            host: std::sync::Mutex::new(host),
        }),
    );
    backend.local_home = Some(home);
    Ok(backend)
}

/// Keeps the host alive for the backend's lifetime and drains it on drop.
#[cfg(feature = "local-host")]
struct LocalGuard {
    host: std::sync::Mutex<harw_local_host::LocalHost>,
}

#[cfg(feature = "local-host")]
impl Drop for LocalGuard {
    fn drop(&mut self) {
        let host = self
            .host
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.shutdown();
    }
}

#[cfg(all(test, feature = "local-host"))]
mod tests {
    use std::time::Duration;

    use harw_protocol::session_port::{FrameSource, PortError, SessionPort};
    use harw_protocol::session_wire::{
        AttachParams, CreateParams, HistoryParams, StreamProfile, SubmitParams, SubmitResult,
    };
    use harw_protocol::{
        ContentPart, Cursor, HostedState, SessionEvent, SessionFrame, TurnEvent, TurnItem,
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::{
        backend::BackendKind, home::AppHome, providers::ProviderStore,
        secrets::test_support::MemoryKeystore,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn model() -> Arc<dyn harw_core::ModelProvider> {
        Arc::new(harw_core::EchoModelProvider::new("hi"))
    }

    #[cfg(feature = "vault-uia-chat")]
    #[test]
    fn local_uia_scope_is_independent_of_model_availability() -> TestResult {
        let app = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let home = AppHome::open(app.path())?;
        let key = uia_home_key(&home);
        assert!(matches_uia_home(&home, app.path()));
        assert!(!matches_uia_home(&home, other.path()));
        assert_ne!(key, uia_home_key(&AppHome::open(other.path())?));

        home.set_active_route("example-api", "example-model")?;
        assert_eq!(home.active_local_model()?, None);
        assert_eq!(uia_home_key(&home), key);

        home.set_active_route(crate::home::LOCAL_ROUTE_ID, "missing-gguf")?;
        assert!(home.local_models_dir().is_none());
        assert!(matches_uia_home(&home, app.path()));
        assert_eq!(uia_home_key(&home), key);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_backend_creates_and_lists_a_session() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let backend = open_local_with_model(home, model(), Vec::new()).await?;
        assert_eq!(backend.kind(), BackendKind::Local);
        let granted = backend.granted();
        assert!(granted.steer && granted.approve);
        let summary = backend
            .port()
            .create(CreateParams {
                workspace: None,
                title: Some("t".into()),
                fork_from: None,
            })
            .await
            .map_err(MobileError::from)?;
        let listed = backend.port().list().await.map_err(MobileError::from)?;
        assert!(listed.iter().any(|s| s.session_id == summary.session_id));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_local_turn_uses_the_chosen_uia_and_the_current_profile_model() -> TestResult {
        use crate::uia::{UiaSetup, UiaStore};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        configure_fixture_xai(&home, &store, &listener, "")?;
        store.activate_route("xai".into(), "grok-previous".into())?;
        let uias = UiaStore::new(dir.path().to_string_lossy().into_owned())?;
        let setup = |identity: &str| UiaSetup {
            name: "Ari".into(),
            identity: identity.into(),
            personality: String::new(),
            user_name: String::new(),
            user_context: String::new(),
            persona: None,
        };
        let chosen = uias.create_uia(setup("Selected phone identity"))?;
        let active = uias.create_uia(setup("Other phone identity"))?;
        uias.activate_uia(active.id.clone())?;
        let backend =
            open_local_home(home, keystore, Vec::new(), (None, None), Arc::default()).await?;

        // Settings changed after host startup. Catalog order is independent
        // of the profile model, and the draft binds only a UIA by ID.
        store.activate_route("xai".into(), "grok-4.6".into())?;
        store.set_route_models(
            "xai".into(),
            vec!["grok-previous".into(), "grok-4.6".into()],
        )?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;
        uias.set_session_uia(session.as_str().into(), Some(chosen.id))?;
        let (request, (reply, _)) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                serve_fixture_reply(&listener, "fixture-key", FixtureReply::Answer),
                async {
                    let mut frames =
                        send_fixture_turn(port, session.clone(), "First prompt").await?;
                    Ok(read_fixture_turn(&mut *frames).await?)
                }
            )
        })
        .await??;
        assert_eq!(request["model"], "grok-4.6");
        let messages = request["messages"].to_string();
        assert!(messages.contains("First prompt"));
        assert!(messages.contains("Selected phone identity"));
        assert!(!messages.contains("Other phone identity"));
        assert_eq!(reply?, "Local fixture reply");
        assert_eq!(store.chat_model(session.as_str().into())?, None);
        let settings = store.home_info()?;
        assert_eq!(settings.active_uia, Some(active.id));
        assert_eq!(settings.active_provider.as_deref(), Some("xai"));
        assert_eq!(settings.active_model.as_deref(), Some("grok-4.6"));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_turn_uses_the_uias_model_and_effort_unless_the_chat_has_its_own() -> TestResult {
        use crate::uia::{UiaSetup, UiaStore};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        // Loopback routes omit the effort unless the route opts in.
        configure_fixture_xai(&home, &store, &listener, "send_reasoning_effort = true\n")?;
        store.set_route_models(
            "xai".into(),
            vec!["grok-previous".into(), "grok-4.6".into()],
        )?;
        store.activate_route("xai".into(), "grok-previous".into())?;
        let backend =
            open_local_home(home, keystore, Vec::new(), (None, None), Arc::default()).await?;
        let port = backend.port();

        // Chosen after host startup; it applies from the next reply.
        let uias = UiaStore::new(dir.path().to_string_lossy().into_owned())?;
        let uia = uias.create_uia(UiaSetup {
            name: "Ari".into(),
            identity: "Selected phone identity".into(),
            personality: String::new(),
            user_name: String::new(),
            user_context: String::new(),
            persona: None,
        })?;
        uias.set_uia_model(
            uia.id.clone(),
            Some("xai/grok-4.6".into()),
            Some("high".into()),
            None,
        )?;
        uias.activate_uia(uia.id)?;

        let inherited = port.create(CreateParams::default()).await?.session_id;
        let request = capture_fixture_turn(port, &listener, &inherited, "UIA model").await?;
        assert_eq!(request["model"], "grok-4.6");
        assert_eq!(request["reasoning_effort"], "high");
        assert!(
            request["messages"]
                .to_string()
                .contains("Selected phone identity")
        );

        let own = port.create(CreateParams::default()).await?.session_id;
        store.set_chat_model(own.as_str().into(), Some("xai/grok-previous".into()))?;
        let request = capture_fixture_turn(port, &listener, &own, "Chat model").await?;
        assert_eq!(request["model"], "grok-previous");
        assert!(request.get("reasoning_effort").is_none());

        // The device default is still usable, but the user did not choose it.
        store.set_route_models("xai".into(), vec!["grok-previous".into()])?;
        let removed = port.create(CreateParams::default()).await?.session_id;
        let mut frames = send_fixture_turn(port, removed, "Removed model").await?;
        let (failure, _) =
            tokio::time::timeout(Duration::from_secs(10), read_fixture_turn(&mut *frames))
                .await??;
        assert!(failure.is_err(), "a removed UIA model must fail the turn");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    /// Puts a complete but unloadable GGUF into the model store; returns its selection.
    fn store_fixture_gguf(home: &AppHome, dir: &std::path::Path) -> TestResult<String> {
        let models = dir.join("gguf");
        std::fs::create_dir_all(&models)?;
        std::fs::write(models.join("x.gguf"), b"GGUF")?;
        std::fs::write(
            models.join("x.gguf.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema": 1,
                "id": "own-x",
                "origin": "imported",
                "file_name": "x.gguf",
                "size_bytes": 4,
                "sha256": "00",
            }))?,
        )?;
        home.set_local_models_dir(models.to_str().ok_or("non-utf8 temp path")?)?;
        Ok(format!("{}/own-x", crate::home::LOCAL_ROUTE_ID))
    }

    #[tokio::test]
    async fn limits_follow_the_chats_own_model_and_never_wait() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let store = ProviderStore::from_parts(home.clone(), MemoryKeystore::new());
        configure_fixture_xai(&home, &store, &listener, "")?;
        store.set_route_models(
            "xai".into(),
            vec!["grok-4.6".into(), "grok-previous".into()],
        )?;
        store.activate_route("xai".into(), "grok-4.6".into())?;
        for (id, window) in [("grok-4.6", 64_000), ("grok-previous", 96_000)] {
            std::fs::write(
                home.home().join("models").join(format!("xai--{id}.toml")),
                format!("id = '{id}'\nprovider = 'xai'\ncontext_window = {window}\n"),
            )?;
        }
        store.set_chat_model("sess-own".into(), Some("xai/grok-previous".into()))?;
        let model = SwitchingModel {
            home: home.clone(),
            baseline_persona: None,
            resolver: store.resolver().clone(),
            current: tokio::sync::Mutex::new(unloaded_chat_provider()),
            agent_roots: std::sync::OnceLock::new(),
            agents_seen: std::sync::Mutex::default(),
        };
        let window = |id: &str| {
            harw_core::ModelProvider::active_model_limits(
                &model,
                &harw_types::SessionId::from_str(id),
            )
            .map(|limits| limits.window_tokens)
        };
        assert_eq!(window("sess-other"), Some(64_000));
        assert_eq!(window("sess-own"), Some(96_000));
        {
            // Another answer holds the model.
            let _busy = model.current.lock().await;
            assert_eq!(window("sess-own"), Some(96_000));
        }

        let local = store_fixture_gguf(&home, dir.path())?;
        store.set_chat_model("sess-device".into(), Some(local))?;
        let configured = Some(u64::from(local_gguf_config().n_ctx));
        assert_eq!(window("sess-device"), configured);
        {
            let _busy = model.current.lock().await;
            assert_eq!(window("sess-device"), configured);
        }

        // A chosen model that is gone never takes the limits of the default.
        store.set_route_models("xai".into(), vec!["grok-4.6".into()])?;
        assert_eq!(window("sess-own"), None);
        assert_eq!(window("sess-other"), Some(64_000));
        Ok(())
    }

    #[tokio::test]
    async fn a_child_agent_uses_the_model_of_its_chat_or_fails() -> TestResult {
        use std::collections::HashMap;
        use std::sync::{Mutex, PoisonError};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let store = ProviderStore::from_parts(home.clone(), MemoryKeystore::new());
        configure_fixture_xai(&home, &store, &listener, "")?;
        store.set_route_models(
            "xai".into(),
            vec!["grok-4.6".into(), "grok-previous".into()],
        )?;
        store.activate_route("xai".into(), "grok-4.6".into())?;
        for (id, window) in [("grok-4.6", 64_000), ("grok-previous", 96_000)] {
            std::fs::write(
                home.home().join("models").join(format!("xai--{id}.toml")),
                format!("id = '{id}'\nprovider = 'xai'\ncontext_window = {window}\n"),
            )?;
        }
        store.set_chat_model("sess-own".into(), Some("xai/grok-previous".into()))?;
        let local = store_fixture_gguf(&home, dir.path())?;
        store.set_chat_model("sess-device".into(), Some(local))?;

        let id = |text: &str| harw_types::SessionId::from_str(text);
        let roots = Arc::new(Mutex::new(HashMap::from([
            (id("sess-child"), id("sess-own")),
            (id("sess-device-child"), id("sess-device")),
        ])));
        let table = Arc::clone(&roots);
        let find: harw_local_host::AgentRootLookup =
            Arc::new(move |agent: &harw_types::SessionId| {
                let table = table.lock().unwrap_or_else(PoisonError::into_inner);
                table.get(agent).cloned()
            });
        let model = SwitchingModel {
            home: home.clone(),
            baseline_persona: None,
            resolver: store.resolver().clone(),
            current: tokio::sync::Mutex::new(unloaded_chat_provider()),
            agent_roots: std::sync::OnceLock::from(find),
            agents_seen: Mutex::default(),
        };
        let window = |text: &str| {
            harw_core::ModelProvider::active_model_limits(&model, &id(text))
                .map(|limits| limits.window_tokens)
        };
        let refusal = |text: &str, agent: Option<bool>| {
            model
                .turn_choice(Some(&id(text)), agent)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default()
        };
        let route = |model: &str| Some(("xai".to_owned(), model.to_owned()));

        let choice = model.turn_choice(Some(&id("sess-child")), Some(true))?;
        assert_eq!(choice.chat, Some(id("sess-own")));
        assert!(choice.agent && choice.setup.persona.is_none());
        assert_eq!(choice.selection, route("grok-previous"));
        assert_eq!(window("sess-child"), Some(96_000));
        assert!(refusal("sess-device-child", Some(true)).contains(ON_DEVICE_AGENTS));

        for (chat, selected) in [("sess-own", "grok-previous"), ("sess-other", "grok-4.6")] {
            for agent in [None, Some(false)] {
                let choice = model.turn_choice(Some(&id(chat)), agent)?;
                assert_eq!(choice.chat, Some(id(chat)));
                assert!(!choice.agent);
                assert_eq!(choice.selection, route(selected));
            }
        }
        assert!(model.chat_runs_on_device("sess-device")?);
        assert!(!model.chat_runs_on_device("sess-own")?);

        // Without its chat a child never falls back to the default model.
        assert!(refusal("sess-unknown", Some(true)).contains(AGENT_WITHOUT_CHAT));
        roots.lock().unwrap_or_else(PoisonError::into_inner).clear();
        assert!(refusal("sess-child", None).contains(AGENT_WITHOUT_CHAT));
        assert_eq!(window("sess-child"), None);
        assert_eq!(window("sess-other"), Some(64_000));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_network_chat_keeps_the_lean_tools_with_an_on_device_default() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        configure_fixture_xai(&home, &store, &listener, "")?;
        home.set_active_route(crate::home::LOCAL_ROUTE_ID, "removed-model")?;
        let backend =
            open_local_home(home, keystore, Vec::new(), (None, None), Arc::default()).await?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;
        store.set_chat_model(session.as_str().into(), Some("xai/grok-4.6".into()))?;

        let request = capture_fixture_turn(port, &listener, &session, "Which tools").await?;
        // The wire renames the dots.
        let plain = |name: &str| name.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let names: Vec<_> = request["tools"]
            .as_array()
            .ok_or("no tool list")?
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .map(plain)
            .collect();
        for wanted in ["fs.read", "agent.result", "hosts.list"] {
            assert!(names.contains(&plain(wanted)), "{wanted}: {names:?}");
        }
        // Without the owner's choice nothing that changes a host is offered.
        assert!(!names.contains(&plain("hosts.edit")), "{names:?}");
        #[cfg(unix)]
        {
            let hosts: Vec<_> = LEAN_TOOLS
                .iter()
                .copied()
                .filter(|name| name.starts_with("hosts."))
                .collect();
            assert_eq!(hosts, harw_tool_hosts::HostToolProvider::TOOL_NAMES);
        }
        // A lean on-device provider sends no tool list, whatever the host offers.
        assert!(local_gguf_config().lean);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_summary_goes_to_the_chats_own_model_without_the_persona() -> TestResult {
        use crate::uia::{UiaSetup, UiaStore};
        use harw_protocol::session_wire::{CommandRunParams, features};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        configure_fixture_xai(&home, &store, &listener, "")?;
        store.set_route_models(
            "xai".into(),
            vec!["grok-4.6".into(), "grok-previous".into()],
        )?;
        store.activate_route("xai".into(), "grok-4.6".into())?;
        // Large enough that no turn compacts on its own.
        store.set_route_context_window("xai".into(), 128_000)?;
        let uias = UiaStore::new(dir.path().to_string_lossy().into_owned())?;
        let uia = uias.create_uia(UiaSetup {
            name: "Ari".into(),
            identity: "Selected phone identity".into(),
            personality: String::new(),
            user_name: String::new(),
            user_context: String::new(),
            persona: None,
        })?;
        uias.activate_uia(uia.id)?;
        let manage = vec![features::MANAGE.into()];
        let backend = open_local_home(home, keystore, manage, (None, None), Arc::default()).await?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;
        store.set_chat_model(session.as_str().into(), Some("xai/grok-previous".into()))?;

        for start in ["First", "Second"] {
            let prompt = format!("{start} {}", "long prompt ".repeat(2_000));
            let request = capture_fixture_turn(port, &listener, &session, prompt.trim()).await?;
            assert_eq!(request["model"], "grok-previous");
            assert!(
                request["messages"]
                    .to_string()
                    .contains("Selected phone identity")
            );
            wait_for_fixture_idle(port, &session).await?;
        }

        let (request, started) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                serve_fixture_reply(&listener, "fixture-key", FixtureReply::Answer),
                async {
                    Ok(port
                        .command_run(CommandRunParams {
                            session_id: Some(session.clone()),
                            line: "/compact".into(),
                            client_msg_id: "compact-1".into(),
                        })
                        .await?)
                }
            )
        })
        .await??;
        assert!(started.ok, "{}", started.text);
        assert_eq!(request["model"], "grok-previous");
        let messages = request["messages"].to_string();
        assert!(messages.contains("long prompt"));
        assert!(!messages.contains("Selected phone identity"));
        wait_for_fixture_idle(port, &session).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_picked_memory_reaches_one_request_and_never_the_history() -> TestResult {
        use crate::device_memory::test_support::{contains, files, pick};
        use crate::{DeviceMemoryStore, MobileDeviceMemorySpace, MobileDeviceMemoryTurnState};
        use harw_protocol::session_wire::{CommandRunParams, features};

        const TEXT: &str = "Prefers oat milk zq-memory";
        let filler = "long prompt ".repeat(2_000);
        let question = format!("What do I drink {filler}end");
        let next = format!("What did I ask {filler}end");
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        configure_fixture_xai(&home, &store, &listener, "")?;
        store.activate_route("xai".into(), "grok-4.6".into())?;
        // Large enough that no turn compacts on its own.
        store.set_route_context_window("xai".into(), 128_000)?;
        let memory =
            DeviceMemoryStore::new(dir.path().to_string_lossy().into_owned(), keystore.clone())?;
        let manage = vec![features::MANAGE.into()];
        let backend = open_local_home(home, keystore, manage, (None, None), Arc::default()).await?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;

        let row = memory.save(
            MobileDeviceMemorySpace::Personal,
            None,
            0,
            TEXT.into(),
            "create-1".into(),
        )?;
        let shown = memory.destination_for_session(session.as_str().into())?;
        assert!(!shown.approved && shown.model == "grok-4.6");
        memory.approve_destination(session.as_str().into(), shown.destination.clone())?;
        let select = |message: &str| {
            memory.select_for_turn(
                session.as_str().into(),
                message.into(),
                vec![pick(&row)],
                shown.destination.clone(),
            )
        };
        let used = || {
            memory
                .turn_use(session.as_str().into())
                .map(|used| used.state)
        };
        select(&question)?;

        let request = capture_fixture_turn(port, &listener, &session, &question).await?;
        assert!(request["messages"].to_string().contains(TEXT));
        wait_for_fixture_idle(port, &session).await?;
        assert_eq!(used(), Some(MobileDeviceMemoryTurnState::Sent));

        // Nothing was picked for the next message, and the history has no memory.
        let request = capture_fixture_turn(port, &listener, &session, &next).await?;
        assert!(!request["messages"].to_string().contains(TEXT));
        wait_for_fixture_idle(port, &session).await?;
        let (ack, replay) = port
            .attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 1,
            })
            .await?;
        let history = port
            .history(HistoryParams {
                session_id: session.clone(),
                before: ack.head,
                limit: 100,
            })
            .await?;
        drop(replay);
        let history = serde_json::to_string(&history)?;
        assert!(history.contains("What do I drink") && !history.contains("zq-memory"));
        for file in files(dir.path())? {
            assert!(!contains(&std::fs::read(&file)?, "zq-memory"));
        }

        // A summary of the chat is not the message the memory was picked for.
        select(&next)?;
        let (request, started) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                serve_fixture_reply(&listener, "fixture-key", FixtureReply::Answer),
                async {
                    Ok(port
                        .command_run(CommandRunParams {
                            session_id: Some(session.clone()),
                            line: "/compact".into(),
                            client_msg_id: "compact-1".into(),
                        })
                        .await?)
                }
            )
        })
        .await??;
        assert!(started.ok, "{}", started.text);
        assert!(!request["messages"].to_string().contains(TEXT));
        assert_eq!(used(), Some(MobileDeviceMemoryTurnState::Waiting));
        wait_for_fixture_idle(port, &session).await?;
        Ok(())
    }

    /// Runs one answered turn and returns the request body the provider saw.
    async fn capture_fixture_turn(
        port: &dyn SessionPort,
        listener: &tokio::net::TcpListener,
        session_id: &harw_types::SessionId,
        prompt: &str,
    ) -> TestResult<serde_json::Value> {
        let (request, (reply, _)) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                serve_fixture_reply(listener, "fixture-key", FixtureReply::Answer),
                async {
                    let mut frames = send_fixture_turn(port, session_id.clone(), prompt).await?;
                    Ok(read_fixture_turn(&mut *frames).await?)
                }
            )
        })
        .await??;
        assert_eq!(reply?, "Local fixture reply");
        Ok(request)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_chat_reports_missing_default_and_answers_with_selected_provider() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        home.set_active_route(crate::home::LOCAL_ROUTE_ID, "removed-model")?;

        let keystore = MemoryKeystore::new();
        let backend = open_local_home(
            home.clone(),
            keystore.clone(),
            Vec::new(),
            (None, None),
            Arc::default(),
        )
        .await?;
        assert_eq!(backend.kind(), BackendKind::Local);
        assert!(backend.granted().steer);
        let port = backend.port();
        let unavailable = port.create(CreateParams::default()).await?.session_id;
        let mut frames =
            send_fixture_turn(port, unavailable.clone(), "Missing default model").await?;
        let (failure, _) =
            tokio::time::timeout(Duration::from_secs(10), read_fixture_turn(&mut *frames))
                .await??;
        assert!(
            failure.is_err(),
            "missing default must report a turn failure"
        );
        assert_eq!(home.active_local_model()?.as_deref(), Some("removed-model"));
        drop(frames);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        std::fs::write(
            home.providers_dir().join("xai.toml"),
            format!(
                "name = \"xai\"\napi = \"openai-chat\"\nbase_url = \"http://{}/v1\"\nauth = \"secrets:route-xai\"\nmodels = [\"grok-4.6\"]\n",
                listener.local_addr()?,
            ),
        )?;
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        store
            .resolver()
            .store("route-xai", b"rejected-fixture-key".to_vec().into())
            .map_err(|error| error.diagnostic())?;
        let selected = port.create(CreateParams::default()).await?.session_id;
        store.set_chat_model(selected.as_str().into(), Some("xai/grok-4.6".into()))?;

        let (rejected, _) = run_fixture_api_turn(
            port,
            &listener,
            &selected,
            "First xAI prompt",
            "rejected-fixture-key",
            FixtureReply::RejectKey,
        )
        .await?;
        let reason = rejected.expect_err("a rejected bearer key must fail the turn");
        assert!(
            reason.contains("401"),
            "unexpected provider failure: {reason}"
        );
        assert!(!reason.contains("rejected-fixture-key"));
        wait_for_fixture_idle(port, &selected).await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        store
            .resolver()
            .store("route-xai", b"rotated-fixture-key".to_vec().into())
            .map_err(|error| error.diagnostic())?;
        let (empty, _) = run_fixture_api_turn(
            port,
            &listener,
            &selected,
            "Reasoning only xAI prompt",
            "rotated-fixture-key",
            FixtureReply::ReasoningOnly,
        )
        .await?;
        let reason = empty.expect_err("reasoning without an answer must fail the turn");
        assert!(
            reason.contains("model returned no usable response"),
            "{reason}"
        );
        wait_for_fixture_idle(port, &selected).await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        // A new local host must be able to explain a prompt with no visible
        // reply even when the original error event was lost with the process.
        drop(backend);
        let backend = open_local_home(
            home.clone(),
            keystore.clone(),
            Vec::new(),
            (None, None),
            Arc::default(),
        )
        .await?;
        let port = backend.port();
        assert_local_failure_notices(port, &selected).await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        let (reply, completed) = run_fixture_api_turn(
            port,
            &listener,
            &selected,
            "Next xAI prompt",
            "rotated-fixture-key",
            FixtureReply::Answer,
        )
        .await?;
        assert_eq!(reply?, "Local fixture reply");
        // A live completion is forwarded before DurableAdvanced. Android
        // reattaches to obtain the authoritative replay and history cursor.
        wait_for_fixture_idle(port, &selected).await?;
        assert_fixture_reply_saved(port, &selected, completed).await?;
        drop(backend);
        let reopened =
            open_local_home(home, keystore, Vec::new(), (None, None), Arc::default()).await?;
        assert_fixture_reply_saved(reopened.port(), &selected, completed).await?;
        assert!(
            reopened
                .port()
                .list()
                .await?
                .iter()
                .any(|session| session.session_id == unavailable)
        );
        Ok(())
    }

    async fn wait_for_fixture_idle(
        port: &dyn SessionPort,
        selected: &harw_types::SessionId,
    ) -> TestResult {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if port.list().await?.iter().any(|session| {
                    session.session_id == *selected && session.state == HostedState::Idle
                }) {
                    return Ok::<(), PortError>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        Ok(())
    }

    const MODEL_FAILURE_NOTICES: [&str; 2] = [
        "The provider rejected the credentials for this request.",
        "The model returned no visible answer.",
    ];

    async fn assert_local_failure_notices(
        port: &dyn SessionPort,
        selected: &harw_types::SessionId,
    ) -> TestResult {
        let (_, mut replay) = port
            .attach(AttachParams {
                session_id: selected.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 32,
            })
            .await?;
        let mut notices = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = replay.next().await? {
                match frame.frame {
                    SessionFrame::Turn(TurnEvent::ItemAdded {
                        item: TurnItem::Error(error),
                        ..
                    }) => {
                        notices.push(error.message);
                    }
                    SessionFrame::Turn(TurnEvent::ItemAdded {
                        item: TurnItem::AssistantMessage(_),
                        ..
                    }) => {
                        return Err(PortError::Protocol(
                            "fixture received a fabricated reply".into(),
                        ));
                    }
                    SessionFrame::Presence { .. } => return Ok::<(), PortError>(()),
                    _ => {}
                }
            }
            Err(PortError::Protocol(
                "fixture replay ended before presence".into(),
            ))
        })
        .await??;
        assert_eq!(notices, MODEL_FAILURE_NOTICES);
        port.detach(selected.clone()).await?;
        Ok(())
    }

    async fn assert_fixture_reply_saved(
        port: &dyn SessionPort,
        selected: &harw_types::SessionId,
        completed: Cursor,
    ) -> TestResult {
        let (ack, mut replay) = port
            .attach(AttachParams {
                session_id: selected.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 32,
            })
            .await?;
        assert_eq!(ack.head.generation, completed.generation);
        assert!(ack.head.durable >= completed.durable);
        let mut replies = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = replay.next().await? {
                if matches!(frame.frame, SessionFrame::Presence { .. }) {
                    return Ok::<(), PortError>(());
                }
                if let Some(message) = fixture_assistant_text(&frame.frame) {
                    replies.push(message);
                }
            }
            Err(PortError::Protocol(
                "fixture replay ended before presence".into(),
            ))
        })
        .await??;
        assert_eq!(replies, ["Local fixture reply"]);
        let history = port
            .history(HistoryParams {
                session_id: selected.clone(),
                before: ack.head,
                limit: 32,
            })
            .await?;
        let saved: Vec<_> = history
            .iter()
            .filter_map(|frame| fixture_assistant_text(&frame.frame))
            .collect();
        assert_eq!(saved, replies);
        port.detach(selected.clone()).await?;
        Ok(())
    }

    enum FixtureReply {
        Answer,
        RejectKey,
        ReasoningOnly,
        HeartbeatOnly,
        LongAnswer,
    }

    fn long_fixture_reply() -> String {
        format!(
            "{}Schluss der Antwort.",
            "Ein ausführlicher Absatz mit Beispielen.\n".repeat(512)
        )
    }

    fn assert_loopback_reply_keeps_its_budget(request: &serde_json::Value) {
        let messages = request["messages"].to_string();
        assert!(!messages.contains("Keep your reasoning and answers short"));
        assert!(!messages.contains("Keep answers short."));
        // The route is called xai, but its destination is a loopback server.
        assert!(
            ["max_completion_tokens", "max_tokens"]
                .into_iter()
                .any(|field| request[field].as_u64().is_some_and(|tokens| tokens > 0))
        );
        assert!(request.get("max_output_tokens").is_none());
    }

    async fn run_fixture_api_turn(
        port: &dyn SessionPort,
        listener: &tokio::net::TcpListener,
        session_id: &harw_types::SessionId,
        prompt: &str,
        expected_key: &str,
        reply: FixtureReply,
    ) -> TestResult<(Result<String, String>, Cursor)> {
        let (request, result) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(serve_fixture_reply(listener, expected_key, reply), async {
                let mut frames = send_fixture_turn(port, session_id.clone(), prompt).await?;
                Ok(read_fixture_turn(&mut *frames).await?)
            })
        })
        .await??;
        assert_eq!(request["model"], "grok-4.6");
        assert_loopback_reply_keeps_its_budget(&request);
        assert_eq!(request["stream"], true);
        let sent = request["messages"].to_string();
        assert!(sent.contains(prompt));
        for notice in MODEL_FAILURE_NOTICES
            .into_iter()
            .chain([INCOMPLETE_MODEL_NOTICE])
        {
            assert!(
                !sent.contains(notice),
                "a local failure notice entered the model context"
            );
        }
        Ok(result)
    }

    fn configure_fixture_xai(
        home: &AppHome,
        store: &ProviderStore,
        listener: &tokio::net::TcpListener,
        options: &str,
    ) -> TestResult {
        let url = format!("http://{}/v1", listener.local_addr()?);
        let slot = crate::secrets::route_target_slot("xai", "openai-chat", &url);
        store
            .resolver()
            .store(&slot, b"fixture-key".to_vec().into())
            .map_err(|error| error.diagnostic())?;
        std::fs::write(
            home.providers_dir().join("xai.toml"),
            format!(
                "name = 'xai'\napi = 'openai-chat'\nbase_url = '{url}'\nauth = 'secrets:{slot}'\nmodels = ['grok-4.6']\nmax_tokens_field = 'max_completion_tokens'\n{options}"
            ),
        )?;
        Ok(())
    }

    const INCOMPLETE_MODEL_NOTICE: &str =
        "The model request failed before a complete reply was available.";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_xai_heartbeats_end_once_with_a_visible_mobile_failure() -> TestResult {
        use crate::TranscriptKind;
        use crate::projection::{FrameAction, SessionState};
        use harw_protocol::session_wire::{DEFAULT_TAIL_ITEMS, features};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        // Match cloud retry policy even though the fixture is on loopback.
        configure_fixture_xai(
            &home,
            &store,
            &listener,
            "stream_idle_timeout_secs = 1\nretry_timeouts = true\n",
        )?;
        home.set_active_route("xai", "grok-4.6")?;
        let features = vec![features::COMPACT.into(), features::COMPACT_REASONING.into()];
        let backend =
            open_local_home(home, keystore, features, (None, None), Arc::default()).await?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;
        let prompt = "Heartbeat only prompt";
        let (failed, _) = run_fixture_api_turn(
            port,
            &listener,
            &session,
            prompt,
            "fixture-key",
            FixtureReply::HeartbeatOnly,
        )
        .await?;
        let reason = failed.expect_err("the idle chat stream must fail");
        assert!(reason.contains("chat stream made no progress"), "{reason}");
        wait_for_fixture_idle(port, &session).await?;

        // Recreate the Android view from the compact tail without any live
        // error retained from the original attachment.
        let (ack, mut replay) = port
            .attach(AttachParams {
                session_id: session.clone(),
                from: None,
                profile: StreamProfile::CompactReasoning,
                tail_items: DEFAULT_TAIL_ITEMS,
            })
            .await?;
        let mut view = SessionState::default();
        view.attached(&ack, true);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = replay.next().await? {
                assert!(matches!(view.observe(&frame), FrameAction::Continue));
                if matches!(frame.frame, SessionFrame::Presence { .. }) {
                    return Ok::<(), PortError>(());
                }
            }
            Err(PortError::Protocol("missing replay presence".into()))
        })
        .await??;
        let snapshot = view.snapshot(&session, true);
        assert!(snapshot.online && snapshot.can_submit);
        assert!(snapshot.running_turn_id.is_none() && snapshot.live_text.is_none());
        assert!(!snapshot.last_turn_interrupted);
        let rows: Vec<_> = snapshot
            .transcript
            .iter()
            .map(|row| (row.kind, row.text.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                (TranscriptKind::User, prompt),
                (TranscriptKind::Error, INCOMPLETE_MODEL_NOTICE),
            ]
        );
        port.detach(session.clone()).await?;

        // The next request must contain the new prompt. An automatic retry
        // would either block the first turn or be first in the accept queue.
        let (reply, _) = run_fixture_api_turn(
            port,
            &listener,
            &session,
            "Explicit follow up",
            "fixture-key",
            FixtureReply::Answer,
        )
        .await?;
        assert_eq!(reply?, "Local fixture reply");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_chat_route_synchronous_overrides_imported_model_until_switched_back()
    -> TestResult {
        use crate::TranscriptKind;
        use crate::projection::{FrameAction, SessionState};
        use harw_protocol::session_wire::{DEFAULT_TAIL_ITEMS, features};

        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::from_parts(home.clone(), keystore.clone());
        configure_fixture_xai(&home, &store, &listener, "")?;
        let models = home.home().join("models");
        std::fs::create_dir_all(&models)?;
        let model_path = models.join("xai--grok-4.6.toml");
        let imported = "id = 'grok-4.6'\nprovider = 'xai'\ncontext_window = 128000\nmax_tokens = 128\nstream = true\n";
        std::fs::write(&model_path, imported)?;
        store.set_route_synchronous("xai".into(), true)?;
        home.set_active_route("xai", "grok-4.6")?;
        let layers = harw_home::config_layers_report_at(home.home(), home.workspace())?.layers;
        let config = harw_config::discover_config(&layers)?;
        assert_eq!(
            config.providers.get("xai").and_then(|route| route.stream),
            Some(false)
        );
        assert!(config.models.values().any(|model| {
            model.id == "grok-4.6" && model.provider == "xai" && model.stream == Some(true)
        }));
        let backend = open_local_home(
            home.clone(),
            keystore.clone(),
            Vec::new(),
            (None, None),
            Arc::default(),
        )
        .await?;
        let port = backend.port();
        let session = port.create(CreateParams::default()).await?.session_id;
        let (request, (reply, _)) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                serve_fixture_reply(&listener, "fixture-key", FixtureReply::Answer),
                async {
                    let mut frames = send_fixture_turn(port, session, "Synchronous prompt").await?;
                    Ok(read_fixture_turn(&mut *frames).await?)
                }
            )
        })
        .await??;
        assert!(
            request
                .get("stream")
                .is_none_or(|stream| stream.as_bool() == Some(false))
        );
        assert_eq!(request["model"], "grok-4.6");
        assert_loopback_reply_keeps_its_budget(&request);
        assert_eq!(reply?, "Synchronous reply");
        store.set_route_synchronous("xai".into(), false)?;
        assert_eq!(std::fs::read_to_string(model_path)?, imported);
        let streaming = port.create(CreateParams::default()).await?.session_id;
        let (reply, completed) = run_fixture_api_turn(
            port,
            &listener,
            &streaming,
            "Streaming prompt",
            "fixture-key",
            FixtureReply::LongAnswer,
        )
        .await?;
        // Even when a test server ignores the requested output reserve,
        // the phone must commit the complete response without clipping it.
        let expected = long_fixture_reply();
        assert_eq!(expected.len(), 21_524);
        assert_eq!(reply?, expected);

        // TurnCompleted can precede DurableAdvanced. Close both the original
        // host and the HTTP fixture before rebuilding Android's compact view.
        wait_for_fixture_idle(port, &streaming).await?;
        port.detach(streaming.clone()).await?;
        drop(backend);
        drop(listener);
        let features = vec![features::COMPACT.into(), features::COMPACT_REASONING.into()];
        let reopened =
            open_local_home(home, keystore, features, (None, None), Arc::default()).await?;
        let port = reopened.port();
        let (ack, mut replay) = port
            .attach(AttachParams {
                session_id: streaming.clone(),
                from: None,
                profile: StreamProfile::CompactReasoning,
                tail_items: DEFAULT_TAIL_ITEMS,
            })
            .await?;
        assert_eq!(ack.session.session_id, streaming);
        assert_eq!(ack.head.generation, completed.generation);
        assert!(ack.head.durable >= completed.durable);
        let mut view = SessionState::default();
        view.attached(&ack, true);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = replay.next().await? {
                assert!(matches!(view.observe(&frame), FrameAction::Continue));
                if matches!(frame.frame, SessionFrame::Presence { .. }) {
                    return Ok::<(), PortError>(());
                }
            }
            Err(PortError::Protocol(
                "missing replay presence after restart".into(),
            ))
        })
        .await??;

        let snapshot = view.snapshot(&streaming, true);
        assert!(
            snapshot.online && snapshot.running_turn_id.is_none() && snapshot.live_text.is_none()
        );
        let mut replies = snapshot
            .transcript
            .iter()
            .filter(|row| row.kind == TranscriptKind::Assistant);
        let saved = replies.next().ok_or("missing saved assistant reply")?;
        assert!(
            replies.next().is_none(),
            "duplicate assistant reply after restart"
        );
        assert!(saved.text.ends_with("Schluss der Antwort."));
        assert_eq!(saved.text, expected);
        port.detach(streaming).await?;
        Ok(())
    }

    async fn send_fixture_turn(
        port: &dyn SessionPort,
        session_id: harw_types::SessionId,
        prompt: &str,
    ) -> Result<Box<dyn FrameSource>, PortError> {
        let (ack, frames) = port
            .attach(AttachParams {
                session_id: session_id.clone(),
                from: None,
                profile: StreamProfile::Full,
                tail_items: 0,
            })
            .await?;
        assert_eq!(ack.session.session_id, session_id);
        assert!(ack.granted.steer);
        assert!(matches!(
            port.submit(SubmitParams {
                session_id,
                text: prompt.into(),
                expect_head: ack.head,
                client_msg_id: prompt.replace(' ', "-").chars().take(64).collect(),
                force: false,
                images: Vec::new(),
                files: Vec::new(),
                rewind_before: None,
            })
            .await?,
            SubmitResult::Accepted { .. }
        ));
        Ok(frames)
    }

    async fn read_fixture_turn(
        frames: &mut dyn FrameSource,
    ) -> Result<(Result<String, String>, Cursor), PortError> {
        let mut text = String::new();
        let mut settled = None;
        while let Some(frame) = frames.next().await? {
            if let Some(message) = fixture_assistant_text(&frame.frame) {
                text.push_str(&message);
            }
            match frame.frame {
                // The first terminal frame counts: a session error can precede
                // the failed turn.
                SessionFrame::Turn(TurnEvent::TurnCompleted { .. }) => {
                    if settled.is_none() {
                        settled = Some((Ok(text.clone()), frame.cursor));
                    }
                }
                SessionFrame::Turn(TurnEvent::TurnFailed { reason, .. })
                | SessionFrame::Session(SessionEvent::SessionError {
                    message: reason, ..
                }) => {
                    if settled.is_none() {
                        settled = Some((Err(reason), frame.cursor));
                    }
                }
                // An attach replays a settled end; the heartbeat after it
                // closes that replay.
                SessionFrame::Heartbeat => {
                    if let Some(result) = settled.take() {
                        return Ok(result);
                    }
                }
                _ => {}
            }
        }
        Err(PortError::Protocol(
            "local attachment ended before the accepted turn settled".into(),
        ))
    }

    fn fixture_assistant_text(frame: &SessionFrame) -> Option<String> {
        let SessionFrame::Turn(TurnEvent::ItemAdded {
            item: TurnItem::AssistantMessage(message),
            ..
        }) = frame
        else {
            return None;
        };
        Some(
            message
                .content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
        )
    }

    async fn serve_fixture_reply(
        listener: &tokio::net::TcpListener,
        expected_key: &str,
        reply: FixtureReply,
    ) -> TestResult<serde_json::Value> {
        let (socket, _) = listener.accept().await?;
        let mut request = BufReader::new(socket);
        let mut line = String::new();
        request.read_line(&mut line).await?;
        assert!(line.starts_with("POST /v1/chat/completions "), "{line}");
        let mut length = 0;
        let mut fixture_key_sent = false;
        loop {
            line.clear();
            if request.read_line(&mut line).await? == 0 || line == "\r\n" {
                break;
            }
            if let Some((header, value)) = line.split_once(':') {
                if header.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse()?;
                }
                if header.eq_ignore_ascii_case("authorization") {
                    fixture_key_sent = value.trim().strip_prefix("Bearer ") == Some(expected_key);
                }
            }
        }
        assert!(fixture_key_sent);
        assert!((1..=128 * 1024).contains(&length));
        let mut payload = vec![0; length];
        request.read_exact(&mut payload).await?;
        let payload: serde_json::Value = serde_json::from_slice(&payload)?;
        if matches!(reply, FixtureReply::LongAnswer) {
            let socket = request.get_mut();
            socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            ).await?;
            let text = long_fixture_reply();
            for part in text.split_inclusive('\n') {
                let frame = serde_json::json!({"choices":[{"index":0,"delta":{"content":part}}]});
                socket
                    .write_all(format!("data: {frame}\n\n").as_bytes())
                    .await?;
            }
            socket.write_all(
                b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ).await?;
            return Ok(payload);
        }
        if matches!(reply, FixtureReply::HeartbeatOnly) {
            let socket = request.get_mut();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await?;
            // Keep the connection busy beyond the configured one-second
            // deadline. A client counting bytes as progress would reach DONE.
            let beat =
                b": heartbeat\n\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n";
            for _ in 0..10 {
                if socket.write_all(beat).await.is_err() {
                    return Ok(payload);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let _ = socket.write_all(b"data: [DONE]\n\n").await;
            return Ok(payload);
        }
        let (status, content_type, body) = if matches!(reply, FixtureReply::RejectKey) {
            (
                "401 Unauthorized",
                "application/json",
                r#"{"error":{"message":"API key rejected","type":"invalid_request_error","code":"invalid_api_key"}}"#,
            )
        } else if matches!(reply, FixtureReply::ReasoningOnly) {
            (
                "200 OK",
                "text/event-stream",
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Still thinking\"},\"finish_reason\":null}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            )
        } else if !payload["stream"].as_bool().unwrap_or(false) {
            (
                "200 OK",
                "application/json",
                r#"{"id":"fixture","object":"chat.completion","created":1,"model":"grok-4.6","choices":[{"index":0,"message":{"role":"assistant","content":"Synchronous reply"},"finish_reason":"stop"}]}"#,
            )
        } else {
            (
                "200 OK",
                "text/event-stream",
                concat!(
                    "data: {\"id\":\"fixture\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"grok-4.6\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Local fixture reply\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"fixture\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"grok-4.6\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        request.get_mut().write_all(response.as_bytes()).await?;
        Ok(payload)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_backend_reopens_with_existing_sessions() -> TestResult {
        let dir = tempfile::tempdir()?;
        let home = AppHome::open(dir.path())?;
        let backend = open_local_with_model(home.clone(), model(), Vec::new()).await?;
        let summary = backend
            .port()
            .create(CreateParams {
                workspace: None,
                title: Some("t".into()),
                fork_from: None,
            })
            .await
            .map_err(MobileError::from)?;
        drop(backend);
        let reopened = open_local_with_model(home, model(), Vec::new()).await?;
        let listed = reopened.port().list().await.map_err(MobileError::from)?;
        assert!(listed.iter().any(|s| s.session_id == summary.session_id));
        Ok(())
    }
}

#[cfg(all(test, not(feature = "local-host")))]
mod tests {
    use super::*;
    use crate::secrets::test_support::MemoryKeystore;

    #[tokio::test]
    async fn open_local_is_unavailable_without_the_feature() {
        let result = open_local(
            PathBuf::from("/nonexistent"),
            MemoryKeystore::new(),
            Vec::new(),
            (None, None),
            Arc::default(),
        )
        .await;
        assert!(matches!(
            result.err(),
            Some(MobileError::Session { detail }) if detail == LOCAL_HOST_UNAVAILABLE
        ));
    }
}

#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
pub(crate) fn uia_profile_key(files: &std::path::Path) -> Option<String> {
    Some(uia_home_key(&uia_runtime_for(files)?.home))
}

/// Pin the selected profile of the actual model runtime being admitted,
/// not of a replacement runtime that could have raced with lookup.
#[cfg(all(feature = "vault-uia-chat", target_os = "android"))]
pub(crate) fn uia_runtime_profile_key(
    runtime: &SwitchingModel,
    files: &std::path::Path,
) -> Option<String> {
    matches_uia_home(&runtime.home, files).then(|| uia_home_key(&runtime.home))
}

/// Opening an authenticated room or Library is a storage operation, not a
/// model request. A missing, changed, or API model must not lock the vault or
/// change its owner. Send and caption retain their independent model checks.
#[cfg(all(feature = "vault-uia-chat", any(target_os = "android", test)))]
fn uia_home_key(home: &crate::home::AppHome) -> String {
    // No raw local profile, path or cloud identity exported to Kotlin.
    // Keep the original derivation domain so opted-in installations reopen.
    let mut key =
        blake3::Hasher::new_derive_key("harw local uia development profile registration v1");
    key.update(home.profile_dir().as_os_str().as_encoded_bytes());
    key.finalize().to_hex().to_string()
}
