//! Provider routes of the on-device harw home.
//!
//! Each route is one `<providers_dir>/<id>.toml` file that deserialises as
//! `harw_config::ProviderToml`. The file references an Android keystore
//! slot bound to the route, API and endpoint. Older route-ID slots remain
//! readable until the user replaces the key.

mod app_models;
#[cfg(feature = "app-provider-management")]
pub mod adapter;
#[cfg(feature = "app-provider-management")]
pub mod content;
#[cfg(feature = "app-provider-management")]
pub mod analysis;
#[cfg(feature = "app-provider-management")]
mod local_translation;
#[cfg(feature = "app-provider-management")]
mod render;
#[cfg(feature = "app-provider-management")]
mod local_chat;
#[cfg(feature = "app-provider-management")]
mod local_document;
#[cfg(feature = "app-provider-management")]
pub use local_document::{LocalDocumentPermit,LocalDocumentReview,ExternalDocumentPermit,ExternalDocumentReview,ExternalDocumentBatch,DocumentProgress,DocumentPhase,DocumentTaskProgress,DocumentTaskPhase};
#[cfg(feature = "app-provider-management")]
pub use local_chat::{LocalChatReview, LocalChatCandidate, LocalChatPermit,ExternalChatReview,ExternalChatRequest,ExternalChatPermit};
#[cfg(feature = "app-provider-management")]
pub use local_translation::{LocalTranslationReview, LocalTranslationCandidate, LocalTranslationPermit, LocalPageRole, LocalPageLiteral, LocalPageFrame, LocalPagePatch, LocalPageCandidate, LocalPagePermit};
pub use app_models::{AppFunction, AppModelAssignment, AppModelChoice, AppModelProvider};

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use harw_config::{ProviderToml, SecretRef};
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroizing;

use crate::home::{AppHome, LOCAL_ROUTE_ID, write_private_atomic};
use crate::secrets::{
    KeystoreSecretResolver, PlatformKeystore, SecretError, route_secret_slot, route_slot,
};
use crate::types::{
    AppHomeInfo, MobileError, ProviderDefaults, ProviderKind, ProviderRoute, ProviderValidation,
    ValidationOutcome,
};

/// Most routes the app keeps.
pub const MAX_ROUTES: usize = 32;
/// Most model ids returned to the UI.
pub const MAX_LISTED_MODELS: usize = 200;
/// Most distinct model ids counted from one discovery.
pub const MAX_DISCOVERED_MODELS: usize = 2000;
/// Largest secret accepted from the UI, in bytes.
pub const MAX_SECRET_INPUT_BYTES: usize = 8 * 1024;

const MAX_ID_LEN: usize = 32;
const MAX_IMPORT_MODELS: usize = 200;
const MAX_URL_LEN: usize = 512;
const MAX_MODEL_LEN: usize = 256;
const MAX_ROUTE_FILE_BYTES: u64 = 64 * 1024;

const API_ANTHROPIC: &str = "anthropic-messages";
const API_OPENAI_RESPONSES: &str = "openai-responses";
const API_OPENAI_CHAT: &str = "openai-chat";
const API_LOCAL_GGUF: &str = "local-gguf";

/// Whether the model of a chat accepts images, as far as the app can tell without asking it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileImageInput {
    Supported,
    Unsupported,
    Unknown,
}

/// Suggested defaults for a provider family.
#[uniffi::export]
pub fn provider_defaults(kind: ProviderKind) -> ProviderDefaults {
    let (base_url, api, secret_required, suggested_model) = match kind {
        ProviderKind::Anthropic => ("https://api.anthropic.com/v1", API_ANTHROPIC, true, ""),
        ProviderKind::OpenAi => ("https://api.openai.com/v1", API_OPENAI_RESPONSES, true, ""),
        ProviderKind::DashScope => (
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            API_OPENAI_CHAT,
            true,
            "qwen3-max",
        ),
        ProviderKind::OpenRouter => ("https://openrouter.ai/api/v1", API_OPENAI_CHAT, true, ""),
        ProviderKind::OpenAiCompatible => ("", API_OPENAI_CHAT, false, ""),
        ProviderKind::LocalGguf => ("", API_LOCAL_GGUF, false, ""),
    };
    ProviderDefaults {
        base_url: base_url.to_owned(),
        api: api.to_owned(),
        secret_required,
        suggested_model: suggested_model.to_owned(),
    }
}

/// Makes a downloaded or imported model the active provider ("On this device").
///
/// Fails unless the model file is complete and readable. The next
/// standalone-mode open (`open_local`) loads it.
#[uniffi::export]
pub fn activate_local_model(
    files_dir: String,
    models_dir: String,
    model_id: String,
) -> Result<(), MobileError> {
    let home = AppHome::open(std::path::Path::new(&files_dir))?;
    crate::models::model_path(models_dir.clone(), model_id.clone())?;
    check_model(&model_id, false).map_err(|message| MobileError::Session { detail: message })?;
    home.set_local_models_dir(&models_dir)?;
    home.set_active_route(LOCAL_ROUTE_ID, &model_id)
}

/// Model id when the on-device model is the active provider, else `None`.
#[uniffi::export]
pub fn active_local_model(files_dir: String) -> Result<Option<String>, MobileError> {
    AppHome::open(std::path::Path::new(&files_dir))?.active_local_model()
}

/// Record the app's configured GGUF directory independently of chat routing.
#[uniffi::export]
pub fn configure_local_models_dir(
    files_dir: String,
    models_dir: String,
) -> Result<(), MobileError> {
    crate::models::local_models(models_dir.clone())?;
    AppHome::open(std::path::Path::new(&files_dir))?.set_local_models_dir(&models_dir)
}

// Separate settings handles share the same route files and encrypted slots.
pub(crate) static ROUTE_WRITES: Mutex<()> = Mutex::new(());

/// Provider routes, their secrets and the active selection.
#[derive(uniffi::Object)]
pub struct ProviderStore {
    home: AppHome,
    secrets: KeystoreSecretResolver,
    #[cfg(feature = "local-host")]
    image_edit_owner: Arc<()>,
}

#[uniffi::export]
impl ProviderStore {
    /// Opens (and scaffolds) the app home below `files_dir`.
    #[uniffi::constructor]
    pub fn new(
        files_dir: String,
        keystore: Arc<dyn PlatformKeystore>,
    ) -> Result<Arc<Self>, MobileError> {
        let home = AppHome::open(std::path::Path::new(&files_dir))?;
        migrate_guessed_windows(&home);
        Ok(Arc::new(Self::from_parts(home, keystore)))
    }

    /// Opaque preference scope, not a path, route, or credential.
    pub fn api_vision_profile_key(&self) -> String {
        blake3::hash(self.home.profile_dir().as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string()
    }

    /// App-configured, exact supported API routes, with no connection or model turn.
    pub fn api_vision_choices(&self) -> Result<Vec<crate::ApiVisionChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            crate::hybrid::api_choices_for(&self.home, &self.secrets)
        }
        #[cfg(not(feature = "local-host"))]
        {
            Ok(Vec::new())
        }
    }

    /// One visibly approved image only; no session ID, text, or transcript is accepted.
    pub async fn api_vision_observe(
        &self,
        choice: crate::ApiVisionChoice,
        image: crate::PromptImage,
    ) -> Result<crate::ApiVisionObservation, MobileError> {
        #[cfg(feature = "local-host")]
        {
            static RUNTIME: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
                std::sync::OnceLock::new();
            let runtime = RUNTIME
                .get_or_init(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .thread_name("harw-api-vision")
                        .enable_all()
                        .build()
                        .ok()
                })
                .as_ref()
                .ok_or_else(|| internal("Vision runtime is unavailable"))?;
            let home = self.home.clone();
            let secrets = self.secrets.clone();
            let job = runtime.spawn(async move {
                crate::hybrid::api_observe_for(&home, &secrets, choice, image).await
            });
            tokio_util::task::AbortOnDropHandle::new(job)
                .await
                .map_err(|_| internal("Vision request was stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, image);
            Err(internal("Vision is not available in this build"))
        }
    }

    /// Reads configured title routes without contacting providers or changing chat defaults.
    pub fn session_title_api_choices(
        &self,
    ) -> Result<Vec<crate::SessionTitleApiChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            crate::session_title::api_choices(&self.home, &self.secrets)
        }
        #[cfg(not(feature = "local-host"))]
        {
            Ok(Vec::new())
        }
    }

    /// One exact configured text backend, with no local or alternate route fallback.
    pub async fn session_title_generate_api(
        &self,
        choice: crate::SessionTitleApiChoice,
        turns: Vec<crate::SessionTitleTurn>,
    ) -> Result<String, MobileError> {
        #[cfg(feature = "local-host")]
        {
            static RUNTIME: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
                std::sync::OnceLock::new();
            let runtime = RUNTIME
                .get_or_init(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .thread_name("harw-session-title")
                        .enable_all()
                        .build()
                        .ok()
                })
                .as_ref()
                .ok_or_else(|| internal("Title runtime unavailable"))?;
            let home = self.home.clone();
            let secrets = self.secrets.clone();
            let job = runtime.spawn(async move {
                crate::session_title::generate_api(&home, &secrets, choice, turns).await
            });
            tokio_util::task::AbortOnDropHandle::new(job)
                .await
                .map_err(|_| internal("Title task stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, turns);
            Err(internal("Title generation is unavailable in this build"))
        }
    }

    /// Device-owned, explicitly configured image editor, independent of any chat transport.
    pub fn api_image_edit_choices(&self) -> Result<Vec<crate::ApiImageEditChoice>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            crate::image_edit_mobile::binding::choices_for(&self.home, &self.secrets)
        }
        #[cfg(not(feature = "local-host"))]
        {
            Ok(Vec::new())
        }
    }

    /// Immutable preview only; never contacts the API.
    pub fn prepare_api_image_edit(
        &self,
        choice: crate::ApiImageEditChoice,
        source_png: Vec<u8>,
        instruction: String,
    ) -> Result<Arc<crate::ApiImageEditDraft>, MobileError> {
        #[cfg(feature = "local-host")]
        {
            use crate::image_edit_mobile::binding::{EditOwner, prepare_for};
            prepare_for(
                &self.home,
                &self.secrets,
                EditOwner::Store(Arc::downgrade(&self.image_edit_owner)),
                choice,
                source_png,
                instruction,
            )
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (choice, source_png, instruction);
            Err(crate::image_edit_mobile::unavailable())
        }
    }

    /// No chat, gateway or host argument. Same exact preview and credential only.
    pub async fn confirm_api_image_edit(
        &self,
        draft: Arc<crate::ApiImageEditDraft>,
        explicitly_synchronous: bool,
    ) -> Result<crate::ApiImageEditAsset, MobileError> {
        #[cfg(feature = "local-host")]
        {
            use crate::image_edit_mobile::binding::{EditOwner, confirm_for};
            static RUNTIME: std::sync::OnceLock<Option<tokio::runtime::Runtime>> =
                std::sync::OnceLock::new();
            let runtime = RUNTIME
                .get_or_init(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .thread_name("harw-api-image-edit")
                        .enable_all()
                        .build()
                        .ok()
                })
                .as_ref()
                .ok_or_else(crate::image_edit_mobile::unavailable)?;
            let home = self.home.clone();
            let secrets = self.secrets.clone();
            let owner = self.image_edit_owner.clone();
            let work = runtime.spawn(async move {
                confirm_for(
                    &home,
                    &secrets,
                    EditOwner::Store(Arc::downgrade(&owner)),
                    draft,
                    explicitly_synchronous,
                )
                .await
            });
            tokio_util::task::AbortOnDropHandle::new(work)
                .await
                .map_err(|_| internal("Image edit request was stopped"))?
        }
        #[cfg(not(feature = "local-host"))]
        {
            let _ = (draft, explicitly_synchronous);
            Err(crate::image_edit_mobile::unavailable())
        }
    }

    /// Paths and active selection of the app home.
    pub fn home_info(&self) -> Result<AppHomeInfo, MobileError> {
        self.home.info()
    }

    /// App-managed routes, sorted by id.
    pub fn routes(&self) -> Result<Vec<ProviderRoute>, MobileError> {
        let active = self.home.active_route()?.map(|(provider, _)| provider);
        let mut routes = Vec::new();
        for (stem, provider) in self.read_all()? {
            let base_url = provider.base_url.clone();
            routes.push(ProviderRoute {
                kind: derive_kind(&provider.api, &base_url),
                default_model: provider.models.first().cloned().unwrap_or_default(),
                has_secret: route_secret_slot(&stem, &provider)
                    .is_some_and(|slot| self.secrets.has(slot)),
                active: active.as_deref() == Some(stem.as_str()),
                base_url,
                id: stem,
            });
        }
        if let Some(model) = self.home.active_local_model()? {
            routes.push(ProviderRoute {
                id: LOCAL_ROUTE_ID.to_owned(),
                kind: ProviderKind::LocalGguf,
                base_url: String::new(),
                default_model: model,
                has_secret: false,
                active: true,
            });
            routes.sort_by(|a, b| a.id.cmp(&b.id));
        }
        Ok(routes)
    }

    /// Validates a route against its endpoint and persists it when usable.
    pub fn save_route(
        &self,
        route: ProviderRoute,
        secret: Vec<u8>,
    ) -> Result<ProviderValidation, MobileError> {
        let secret = Zeroizing::new(secret);
        ensure_outside_runtime()?;
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let existing = self.read_all()?;
        let mut prepared = match self.prepare(&route, &secret, &existing) {
            Ok(prepared) => prepared,
            Err(message) => return Ok(invalid_route(message)),
        };
        let mut validation = discover_blocking(
            &prepared.id,
            &prepared.provider,
            prepared.key.as_ref().map(|key| key.expose_secret()),
        )?;
        if persists(validation.outcome) {
            if validation.outcome == ValidationOutcome::Valid {
                merge_discovered_models(&mut prepared.provider.models,&validation.models);
                prepared.text=toml::to_string(&prepared.provider)
                    .map_err(|_|internal("could not render the discovered model list"))?;
            }
            self.persist_prepared(prepared)?;
            validation.saved = true;
        }
        Ok(validation)
    }

    /// Stores a route copied from a catalog without a secret and without a
    /// network check. Refuses to replace an existing route. `models` are kept
    /// in order (the first is the default); the key is entered later.
    pub fn import_route(
        &self,
        route: ProviderRoute,
        models: Vec<String>,
    ) -> Result<(), MobileError> {
        let session = |detail: &str| MobileError::Session {
            detail: detail.to_owned(),
        };
        let clean =
            clean_route(&route).map_err(|message| MobileError::Session { detail: message })?;
        if models.len() > MAX_IMPORT_MODELS {
            return Err(session("too many models to import"));
        }
        for model in &models {
            check_model(model, false)
                .map_err(|message| MobileError::Session { detail: message })?;
        }
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let existing = self.read_all()?;
        if existing.iter().any(|(stem, _)| *stem == clean.id) {
            return Err(session("a provider route with this id already exists"));
        }
        if existing.len() >= MAX_ROUTES {
            return Err(session("too many provider routes"));
        }
        let (text, _) = render_route(&clean, false)
            .map_err(|message| MobileError::Session { detail: message })?;
        let mut table: toml::Table = toml::from_str(&text)
            .map_err(|_| internal("the rendered provider route is invalid"))?;
        let mut list: Vec<String> = Vec::new();
        if !clean.model.is_empty() {
            list.push(clean.model.clone());
        }
        for model in models {
            if !list.contains(&model) {
                list.push(model);
            }
        }
        table.insert(
            "models".to_owned(),
            toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
        );
        let rendered = toml::to_string(&table)
            .map_err(|_| internal("could not render the provider route file"))?;
        toml::from_str::<ProviderToml>(&rendered)
            .map_err(|_| internal("the rendered provider route is invalid"))?;
        write_private_atomic(&self.route_path(&clean.id), rendered.as_bytes())?;
        Ok(())
    }

    /// Re-checks a stored route against its endpoint. Persists nothing.
    pub fn validate_route(&self, route_id: String) -> Result<ProviderValidation, MobileError> {
        ensure_outside_runtime()?;
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        let key = match provider.auth.as_ref() {
            Some(_) => match route_secret_slot(&route_id, &provider)
                .ok_or(SecretError::InvalidSlot)
                .and_then(|slot| self.secrets.resolve_slot(slot))
            {
                Ok(key) => Some(key),
                Err(_) => {
                    return Ok(invalid_route(
                        "the stored API key could not be read".to_owned(),
                    ));
                }
            },
            None => None,
        };
        discover_blocking(
            &route_id,
            &provider,
            key.as_ref().map(|key| key.expose_secret()),
        )
    }

    /// Re-discover and persist models for one exact saved provider. Discovery
    /// runs outside the write lock; a changed route makes the result stale.
    /// Existing explicitly listed models and their order remain intact.
    pub fn refresh_route_catalog(&self, route_id:String) -> Result<ProviderValidation,MobileError> {
        ensure_outside_runtime()?;
        self.refresh_catalog_with(&route_id, discover_blocking)
    }

    /// The models stored in a route, the default first.
    pub fn route_models(&self, route_id: String) -> Result<Vec<String>, MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        Ok(provider.models.clone())
    }

    /// Replaces the model list of a route (order kept, the first is the
    /// default). Does not touch the secret and makes no network call.
    pub fn set_route_models(
        &self,
        route_id: String,
        models: Vec<String>,
    ) -> Result<(), MobileError> {
        let session = |detail: &str| MobileError::Session {
            detail: detail.to_owned(),
        };
        check_id(&route_id).map_err(|_| unknown_route())?;
        let mut list: Vec<String> = Vec::new();
        for model in models {
            let model = model.trim().to_owned();
            if model.is_empty() || list.contains(&model) {
                continue;
            }
            check_model(&model, false)
                .map_err(|message| MobileError::Session { detail: message })?;
            list.push(model);
        }
        if list.is_empty() {
            return Err(session("a provider route needs at least one model"));
        }
        if list.len() > MAX_IMPORT_MODELS {
            return Err(session("too many models"));
        }
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        let path = self.route_path(&route_id);
        let text = std::fs::read_to_string(&path)
            .map_err(|_| internal("the provider route file could not be read"))?;
        let mut table: toml::Table =
            toml::from_str(&text).map_err(|_| internal("the provider route file is invalid"))?;
        table.insert(
            "models".to_owned(),
            toml::Value::Array(list.into_iter().map(toml::Value::String).collect()),
        );
        let rendered = toml::to_string(&table)
            .map_err(|_| internal("could not render the provider route file"))?;
        let stored = toml::from_str::<ProviderToml>(&rendered)
            .map_err(|_| internal("the rendered provider route is invalid"))?;
        write_private_atomic(&path, rendered.as_bytes())?;
        let _ = self.ensure_model_files(&route_id, &stored, WindowChange::Keep);
        Ok(())
    }

    /// Whether the owner explicitly opted out of streaming for this route.
    pub fn route_synchronous(&self, route_id: String) -> Result<bool, MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        Ok(provider.stream == Some(false))
    }

    /// Changes a route's mode for new requests without touching the credential.
    pub fn set_route_synchronous(
        &self,
        route_id: String,
        synchronous: bool,
    ) -> Result<(), MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        let path = self.route_path(&route_id);
        let text = std::fs::read_to_string(&path)
            .map_err(|_| internal("the provider route file could not be read"))?;
        let mut table: toml::Table =
            toml::from_str(&text).map_err(|_| internal("the provider route file is invalid"))?;
        if synchronous {
            table.insert("stream".into(), toml::Value::Boolean(false));
        } else {
            table.remove("stream");
        }
        let rendered = toml::to_string(&table)
            .map_err(|_| internal("could not render the provider route file"))?;
        toml::from_str::<ProviderToml>(&rendered)
            .map_err(|_| internal("the rendered provider route is invalid"))?;
        write_private_atomic(&path, rendered.as_bytes())?;
        Ok(())
    }

    /// Festgelegtes Kontextfenster (Token) des Standardmodells dieses Providers; `None`, wenn keines
    /// gespeichert ist und damit die bekannten Grenzen des Modells gelten.
    pub fn route_context_window(&self, route_id: String) -> Result<Option<u64>, MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        Ok(provider.models.first().and_then(|model| {
            let text = std::fs::read_to_string(self.model_file(&route_id, model)).ok()?;
            toml::from_str::<toml::Table>(&text)
                .ok()?
                .get("context_window")?
                .as_integer()
                .and_then(|n| u64::try_from(n).ok())
                .filter(|n| *n > 0)
        }))
    }

    /// Setzt das Kontextfenster für alle Modelle dieses Providers. Es bestimmt, wann der Chat verdichtet wird.
    /// Ohne festgelegten Wert gelten die bekannten Grenzen des Modells, sonst 128.000 Token bei einem
    /// Cloud-Modell und 32.768 bei einem eigenen Server.
    pub fn set_route_context_window(
        &self,
        route_id: String,
        tokens: u64,
    ) -> Result<(), MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        if !(4_096..=2_000_000).contains(&tokens) {
            return Err(MobileError::Session {
                detail: "Kontextfenster muss zwischen 4096 und 2000000 Token liegen".into(),
            });
        }
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        self.ensure_model_files(&route_id, &provider, WindowChange::Set(tokens))
    }

    /// Entfernt das festgelegte Kontextfenster aller Modelle dieses Providers; danach gelten wieder die
    /// bekannten Grenzen des jeweiligen Modells.
    pub fn clear_route_context_window(&self, route_id: String) -> Result<(), MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        self.ensure_model_files(&route_id, &provider, WindowChange::Clear)
    }

    /// Removes the route file and its secret, and deselects it when active.
    pub fn delete_route(&self, route_id: String) -> Result<(), MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let provider = self.load_route(&route_id)?;
        let legacy = route_slot(&route_id);
        if let Some(slot) = provider
            .as_ref()
            .and_then(|p| route_secret_slot(&route_id, p))
            && slot != legacy
        {
            self.secrets.remove(slot).map_err(secret_failure)?;
        }
        self.secrets.remove(&legacy).map_err(secret_failure)?;
        // A failed Keystore operation must remain retryable. The exact
        // destination slot is known only while this route file still exists.
        if provider.is_some() {
            match std::fs::remove_file(self.route_path(&route_id)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(internal("could not remove the provider route file")),
            }
        }
        self.home.clear_active_route_if(&route_id)
    }

    /// Explicit model binding for an ordinary on-device chat. None inherits
    /// the profile default; this is intentionally separate from activation.
    pub fn chat_model(&self, session_id: String) -> Result<Option<String>, MobileError> {
        crate::uia::chat_model(&self.home, &session_id)
    }

    /// Model the next reply uses: chat binding, else the choice of the chat's
    /// UIA. None means the device default. For display only.
    pub fn effective_chat_model(
        &self,
        session_id: Option<String>,
        uia_id: Option<String>,
    ) -> Result<Option<String>, MobileError> {
        crate::uia::chat_model_setup(&self.home, session_id.as_deref(), uia_id.as_deref())
            .map(|(model, _)| model)
    }

    /// Image input of the model the next reply uses. A new chat uses `selection`, an existing one
    /// its own model. An on-device model is `Unknown`: its projector decides. Reads only saved
    /// settings, no secrets and no network.
    pub fn chat_image_input(
        &self,
        session_id: Option<String>,
        selection: Option<String>,
    ) -> Result<MobileImageInput, MobileError> {
        let model = match (session_id.as_deref(), selection) {
            (None, Some(selection)) => Some(selection),
            (session_id, _) => crate::uia::chat_model_setup(&self.home, session_id, None)?.0,
        };
        let route = match model {
            Some(model) => Some(validated_chat_route(&self.home, &model)?),
            None => self.home.active_route()?,
        };
        match route {
            Some((route, model)) if route != LOCAL_ROUTE_ID && !model.is_empty() => {
                route_image_input(&self.home, &route, &model)
            }
            _ => Ok(MobileImageInput::Unknown),
        }
    }

    /// Validate a draft or existing chat selection without changing any defaults.
    pub fn validate_chat_model(&self, selection: String) -> Result<(), MobileError> {
        validated_chat_route(&self.home, &selection).map(|_| ())
    }

    pub fn set_chat_model(
        &self,
        session_id: String,
        selection: Option<String>,
    ) -> Result<(), MobileError> {
        if let Some(selection) = selection.as_deref() {
            validated_chat_route(&self.home, selection)?;
        }
        crate::uia::set_chat_model(&self.home, &session_id, selection)
    }

    /// Local GGUF conversation image policy; independent of standalone
    /// Library descriptions and private Assistant media.
    pub fn chat_direct_vision(&self, session_id: String) -> Result<bool, MobileError> {
        crate::uia::chat_direct_vision(&self.home, &session_id)
    }

    pub fn set_chat_direct_vision(
        &self,
        session_id: String,
        direct: bool,
    ) -> Result<(), MobileError> {
        crate::uia::set_chat_direct_vision(&self.home, &session_id, direct)
    }

    /// Makes a route and model the active selection.
    pub fn activate_route(&self, route_id: String, model: String) -> Result<(), MobileError> {
        check_id(&route_id).map_err(|_| unknown_route())?;
        check_model(&model, false).map_err(|message| MobileError::Session { detail: message })?;
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let provider = self.load_route(&route_id)?.ok_or_else(unknown_route)?;
        let path = self.route_path(&route_id);
        if provider.models.first() == Some(&model) {
            return self.home.set_active_route(&route_id, &model);
        }
        if !provider.models.contains(&model) && provider.models.len() >= MAX_IMPORT_MODELS {
            return Err(MobileError::Session {
                detail: "too many models".to_owned(),
            });
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|_| internal("could not read the provider route file"))?;
        let mut table: toml::Table = toml::from_str(&text)
            .map_err(|_| internal("the provider route file is not valid TOML"))?;
        let models = std::iter::once(model.clone())
            .chain(provider.models.into_iter().filter(|id| id != &model))
            .map(toml::Value::String)
            .collect();
        table.insert("models".to_owned(), toml::Value::Array(models));
        let rendered = toml::to_string(&table)
            .map_err(|_| internal("could not render the provider route file"))?;
        toml::from_str::<ProviderToml>(&rendered)
            .map_err(|_| internal("the rendered provider route is invalid"))?;
        write_private_atomic(&path, rendered.as_bytes())?;
        self.home.set_active_route(&route_id, &model)
    }
}

impl ProviderStore {
    pub(crate) fn from_parts(home: AppHome, keystore: Arc<dyn PlatformKeystore>) -> Self {
        Self {
            home,
            secrets: KeystoreSecretResolver::new(keystore),
            #[cfg(feature = "local-host")]
            image_edit_owner: Arc::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn home(&self) -> &AppHome {
        &self.home
    }

    pub(crate) fn resolver(&self) -> &KeystoreSecretResolver {
        &self.secrets
    }

    fn route_path(&self, id: &str) -> PathBuf {
        self.home.providers_dir().join(format!("{id}.toml"))
    }

    // Only the transport is substituted in tests. Both snapshots and the
    // entire commit use the same writer lock across all settings handles.
    fn refresh_catalog_with(
        &self,
        route_id: &str,
        discover: impl FnOnce(
            &str,
            &ProviderToml,
            Option<&str>,
        ) -> Result<ProviderValidation, MobileError>,
    ) -> Result<ProviderValidation, MobileError> {
        check_id(route_id).map_err(|_| unknown_route())?;
        let path = self.route_path(route_id);
        let (mut provider, before, credential, key) = {
            let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
            let (provider, before) =
                read_route_snapshot(&path, route_id).ok_or_else(unknown_route)?;
            let (credential, key) = match provider.auth.as_ref() {
                Some(_) => {
                    let slot = route_secret_slot(route_id, &provider).ok_or_else(unknown_route)?;
                    let credential = crate::secrets::CatalogCredential::watch(slot);
                    let Ok(key) = self.secrets.resolve_slot(slot) else {
                        return Ok(invalid_route("the stored API key could not be read".into()));
                    };
                    (Some(credential), Some(key))
                }
                None => (None, None),
            };
            (provider, before, credential, key)
        };

        let response = discover(route_id, &provider, key.as_ref().map(|key| key.expose_secret()));
        drop(key);
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        // Two rotations can restore byte-identical TOML with a different key.
        // Even a late rejection must not be attributed to the replacement.
        if credential.as_ref().is_some_and(|pin| pin.revoked())
            || route_revision(&path).as_deref() != Some(before.as_str())
        {
            return Ok(invalid_route(
                "provider changed during model discovery; refresh again".into(),
            ));
        }
        let mut result = response?;
        if result.outcome != ValidationOutcome::Valid {
            return Ok(result);
        }
        if merge_discovered_models(&mut provider.models, &result.models) {
            let text = toml::to_string(&provider)
                .map_err(|_| internal("could not render the refreshed model list"))?;
            write_private_atomic(&path, text.as_bytes())?;
            let _ = self.ensure_model_files(route_id, &provider, WindowChange::Keep);
        }
        result.saved = true;
        Ok(result)
    }

    /// Reads one app-managed route file. `None` when absent or foreign.
    fn load_route(&self, id: &str) -> Result<Option<ProviderToml>, MobileError> {
        if check_id(id).is_err() {
            return Ok(None);
        }
        Ok(read_route_file(&self.route_path(id), id))
    }

    /// All app-managed routes as `(stem, config)`, sorted, at most `MAX_ROUTES`.
    fn read_all(&self) -> Result<Vec<(String, ProviderToml)>, MobileError> {
        let dir = self.home.providers_dir();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(internal("could not list the provider routes")),
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .take(MAX_ROUTES * 2)
            .collect();
        paths.sort();
        let mut routes = Vec::new();
        for path in paths {
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            if let Some(provider) = read_route_file(&path, &stem) {
                routes.push((stem, provider));
            }
            if routes.len() >= MAX_ROUTES {
                break;
            }
        }
        Ok(routes)
    }

    /// Validates the UI input and renders the route file. Err is a user message.
    fn prepare(
        &self,
        route: &ProviderRoute,
        secret: &[u8],
        existing: &[(String, ProviderToml)],
    ) -> Result<Prepared, String> {
        let clean = clean_route(route)?;
        let given = clean_secret(secret)?;
        let previous = existing
            .iter()
            .find(|(stem, _)| *stem == clean.id)
            .map(|(_, route)| route);
        if previous.is_none() && existing.len() >= MAX_ROUTES {
            return Err("too many provider routes".to_owned());
        }
        let api = api_for(clean.kind);
        let same_target = previous.filter(|route| {
            route.base_url.trim_end_matches('/') == clean.base_url.trim_end_matches('/')
                && route.api == api
        });
        let previous_slot = previous.and_then(|route| route_secret_slot(&clean.id, route));
        let (key, new_secret, slot) = match given {
            Some(bytes) => {
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| "the API key must be UTF-8 text".to_owned())?;
                let slot = crate::secrets::next_route_slot(
                    &clean.id,
                    &api,
                    &clean.base_url,
                    previous_slot,
                );
                (
                    Some(SecretString::from(text.to_owned())),
                    Some(bytes),
                    Some(slot),
                )
            }
            None if previous_slot.is_some() || self.secrets.has(&route_slot(&clean.id)) => {
                let slot = same_target
                    .and_then(|route| route_secret_slot(&clean.id, route))
                    .ok_or("an API key is required when the provider endpoint or API changes")?;
                let key = self
                    .secrets
                    .resolve_slot(slot)
                    .map_err(|e: SecretError| e.diagnostic().to_owned())?;
                (Some(key), None, Some(slot.to_owned()))
            }
            None if clean.kind == ProviderKind::OpenAiCompatible => (None, None, None),
            None => return Err("an API key is required for this provider".to_owned()),
        };
        let (_, mut provider) = render_route(&clean, false)?;
        provider.auth = slot.map(SecretRef::Secrets);
        if let Some(previous) = same_target {
            let mut merged_models = provider.models;
            for model in &previous.models {
                if !merged_models.contains(model) {
                    merged_models.push(model.clone());
                }
            }
            let auth = provider.auth;
            provider = previous.clone();
            provider.auth = auth;
            provider.api_key = None;
            provider.headers.retain(|name, value| {
                !ProviderToml::is_sensitive_header_name(name) || value.parse::<SecretRef>().is_ok()
            });
            provider.models = merged_models;
        }
        let text = toml::to_string(&provider)
            .map_err(|_| "could not render the provider route".to_owned())?;
        Ok(Prepared {
            id: clean.id,
            text,
            provider,
            key,
            new_secret,
            previous_slot: previous_slot.map(str::to_owned),
        })
    }

    fn persist_prepared(&self, prepared: Prepared) -> Result<(), MobileError> {
        let slot = route_secret_slot(&prepared.id, &prepared.provider);
        let mut staged = None;
        if let Some(bytes) = prepared.new_secret {
            let dest =
                slot.ok_or_else(|| internal("the provider credential reference is invalid"))?;
            if prepared.previous_slot.as_deref() != Some(dest) && !self.secrets.has(dest) {
                staged = Some(dest);
            }
            self.secrets.store(dest, bytes).map_err(secret_failure)?;
        }
        // The atomic file replacement is the commit point for changing a
        // destination. Until then old readers still have their original slot.
        if let Err(error) =
            write_private_atomic(&self.route_path(&prepared.id), prepared.text.as_bytes())
        {
            if let Some(staged) = staged {
                let _ = self.secrets.remove(staged);
            }
            return Err(error);
        }
        if let Some(previous) = prepared.previous_slot.as_deref()
            && Some(previous) != slot
        {
            // Publication already committed. A cleanup error must not be
            // reported as a failed update and invite a duplicate write.
            let _ = self.secrets.remove(previous);
        }
        let _ = self.ensure_model_files(&prepared.id, &prepared.provider, WindowChange::Keep);
        Ok(())
    }
}

struct Prepared {
    id: String,
    text: String,
    provider: ProviderToml,
    key: Option<SecretString>,
    new_secret: Option<Zeroizing<Vec<u8>>>,
    previous_slot: Option<String>,
}

struct CleanRoute {
    id: String,
    kind: ProviderKind,
    base_url: String,
    model: String,
}

fn internal(detail: &str) -> MobileError {
    MobileError::Internal {
        detail: detail.to_owned(),
    }
}

fn unknown_route() -> MobileError {
    MobileError::Session {
        detail: "unknown provider route".to_owned(),
    }
}

fn secret_failure(error: SecretError) -> MobileError {
    MobileError::Internal {
        detail: error.diagnostic().to_owned(),
    }
}

fn ensure_outside_runtime() -> Result<(), MobileError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(internal(
            "provider validation must not run on the async runtime",
        ));
    }
    Ok(())
}

fn invalid_route(detail: String) -> ProviderValidation {
    ProviderValidation {
        outcome: ValidationOutcome::InvalidRoute,
        http_status: None,
        model_count: 0,
        models: Vec::new(),
        detail: Some(detail),
        saved: false,
    }
}

fn outcome_only(
    outcome: ValidationOutcome,
    status: Option<u16>,
    detail: &str,
) -> ProviderValidation {
    ProviderValidation {
        outcome,
        http_status: status,
        model_count: 0,
        models: Vec::new(),
        detail: Some(detail.to_owned()),
        saved: false,
    }
}

fn route_revision(path:&std::path::Path)->Option<String> {
    use std::io::Read;
    let file=std::fs::File::open(path).ok()?;
    let meta=file.metadata().ok()?;
    if !meta.is_file() || meta.len()>MAX_ROUTE_FILE_BYTES{return None;}
    let mut text=String::new();
    file.take(MAX_ROUTE_FILE_BYTES+1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_ROUTE_FILE_BYTES).then_some(text)
}

/// Keep the user's default and explicit selections; add only bounded,
/// syntactically valid IDs from this same provider's successful discovery.
fn merge_discovered_models(models:&mut Vec<String>,found:&[String])->bool {
    let before=models.len();
    for model in found {
        if models.len()>=MAX_IMPORT_MODELS {break;}
        if check_model(model,false).is_ok() && !models.contains(model) {
            models.push(model.clone());
        }
    }
    models.len()!=before
}

fn persists(outcome: ValidationOutcome) -> bool {
    matches!(
        outcome,
        ValidationOutcome::Valid
            | ValidationOutcome::DiscoveryUnsupported
            | ValidationOutcome::NotChecked
    )
}

/// `^[a-z0-9][a-z0-9-]{0,31}$`
fn check_id(id: &str) -> Result<(), String> {
    let bytes = id.as_bytes();
    let ok = match bytes.split_first() {
        Some((first, rest)) => {
            bytes.len() <= MAX_ID_LEN
                && (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        }
        None => false,
    };
    if ok {
        Ok(())
    } else {
        Err("the route id must be 1-32 lowercase letters, digits or dashes".to_owned())
    }
}

fn check_model(model: &str, allow_empty: bool) -> Result<(), String> {
    if model.is_empty() {
        return if allow_empty {
            Ok(())
        } else {
            Err("a model is required".to_owned())
        };
    }
    if model.chars().count() > MAX_MODEL_LEN
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("the model id must be 1-256 characters without spaces".to_owned());
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

fn check_base_url(raw: &str, kind: ProviderKind) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = if trimmed.is_empty() {
        provider_defaults(kind).base_url
    } else {
        trimmed.to_owned()
    };
    if url.is_empty() {
        return Err("a base URL is required for this provider".to_owned());
    }
    if url.len() > MAX_URL_LEN {
        return Err("the base URL is too long".to_owned());
    }
    if url.contains('#') || url.contains('?') {
        return Err("the base URL must not contain a query or fragment".to_owned());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("the base URL must not contain spaces".to_owned());
    }
    let uri: http::Uri = url
        .parse()
        .map_err(|_| "the base URL is not a valid URL".to_owned())?;
    let authority = uri
        .authority()
        .ok_or_else(|| "the base URL needs a host".to_owned())?;
    if authority.as_str().contains('@') {
        return Err("the base URL must not contain credentials".to_owned());
    }
    if uri.query().is_some() {
        return Err("the base URL must not contain a query or fragment".to_owned());
    }
    match uri.scheme_str() {
        Some("https") => Ok(url),
        Some("http")
            if kind == ProviderKind::OpenAiCompatible && is_loopback_host(authority.host()) =>
        {
            Ok(url)
        }
        Some("http") => Err("the base URL must use https".to_owned()),
        _ => Err("the base URL must be an https URL".to_owned()),
    }
}

fn clean_route(route: &ProviderRoute) -> Result<CleanRoute, String> {
    if route.kind == ProviderKind::LocalGguf {
        return Err("the on-device model is chosen on the Models screen".to_owned());
    }
    if route.id == LOCAL_ROUTE_ID {
        return Err("this route id is reserved for the on-device model".to_owned());
    }
    check_id(&route.id)?;
    let base_url = check_base_url(&route.base_url, route.kind)?;
    check_model(&route.default_model, true)?;
    Ok(CleanRoute {
        id: route.id.clone(),
        kind: route.kind,
        base_url,
        model: route.default_model.clone(),
    })
}

/// Trims the UI secret. `None` when it is empty.
fn clean_secret(secret: &[u8]) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    if secret.len() > MAX_SECRET_INPUT_BYTES {
        return Err("the API key is too long".to_owned());
    }
    let text =
        std::str::from_utf8(secret).map_err(|_| "the API key must be UTF-8 text".to_owned())?;
    let trimmed = text.trim();
    if trimmed.chars().any(char::is_control) {
        return Err("the API key must not contain control characters".to_owned());
    }
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(Zeroizing::new(trimmed.as_bytes().to_vec())))
}

fn api_for(kind: ProviderKind) -> String {
    provider_defaults(kind).api
}

/// Classify the actual route with the same URL parser and protocol rules
/// used for the outgoing foreground request, independent of the route name.
#[uniffi::export]
pub fn provider_is_direct_xai(kind: ProviderKind, base_url: String) -> bool {
    #[cfg(feature = "app-provider-management")]
    {
        check_base_url(&base_url, kind)
            .is_ok_and(|url| harw_provider_http::is_direct_xai(&api_for(kind), &url))
    }
    #[cfg(not(feature = "app-provider-management"))]
    {
        let _ = (kind, base_url);
        false
    }
}

fn render_route(clean: &CleanRoute, with_auth: bool) -> Result<(String, ProviderToml), String> {
    let mut table = toml::Table::new();
    table.insert("name".to_owned(), toml::Value::String(clean.id.clone()));
    table.insert("api".to_owned(), toml::Value::String(api_for(clean.kind)));
    table.insert(
        "base_url".to_owned(),
        toml::Value::String(clean.base_url.clone()),
    );
    if with_auth {
        table.insert(
            "auth".to_owned(),
            toml::Value::String(format!("secrets:{}", route_slot(&clean.id))),
        );
    }
    let mut models: Vec<_> = std::iter::once(clean.model.clone())
        .filter(|model| !model.is_empty())
        .collect();
    #[cfg(feature = "app-provider-management")]
    if clean.kind == ProviderKind::OpenAiCompatible
        && harw_provider_http::is_azure_foundry_chat(&clean.id, &clean.base_url)
    {
        for model in harw_provider_http::azure_foundry_vision_deployments() {
            if !models
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(model))
            {
                models.push(model.to_owned());
            }
        }
    }
    table.insert(
        "models".to_owned(),
        toml::Value::try_from(models)
            .map_err(|_| "could not render the provider model list".to_owned())?,
    );
    let text =
        toml::to_string(&table).map_err(|_| "could not render the provider route".to_owned())?;
    let provider = toml::from_str::<ProviderToml>(&text)
        .map_err(|_| "the rendered provider route is invalid".to_owned())?;
    Ok((text, provider))
}

/// Resolve an explicit selection only from the app's saved catalog or complete
/// GGUF store. Split once: provider model IDs may themselves contain slashes.
pub(crate) fn validated_chat_route(
    home: &AppHome,
    selection: &str,
) -> Result<(String, String), MobileError> {
    let invalid = |detail: &str| MobileError::Session {
        detail: detail.to_owned(),
    };
    let (route, model) = selection
        .split_once('/')
        .ok_or_else(|| invalid("Ungültige Modellzuordnung."))?;
    check_id(route).map_err(|_| invalid("Ungültiger Provider."))?;
    check_model(model, false).map_err(|message| MobileError::Session { detail: message })?;
    if route == LOCAL_ROUTE_ID {
        let dir = home
            .local_models_dir()
            .ok_or_else(|| invalid("Der lokale Modellordner fehlt."))?;
        crate::models::model_path(dir, model.to_owned())?;
    } else {
        let path = home.providers_dir().join(format!("{route}.toml"));
        let provider = read_route_file(&path, route).ok_or_else(unknown_route)?;
        if !provider.models.iter().any(|id| id == model) {
            return Err(invalid(
                "Dieses Modell ist nicht mehr beim Provider gespeichert.",
            ));
        }
    }
    Ok((route.to_owned(), model.to_owned()))
}

/// The layered configuration of the app home, as a chat uses it.
fn route_config(home: &AppHome) -> Result<harw_config::ResolvedConfig, MobileError> {
    let layers = harw_home::config_layers_report_at(home.home(), home.workspace())
        .map_err(|e| MobileError::Internal {
            detail: e.to_string(),
        })?
        .layers;
    let mut config = harw_config::discover_config(&layers).map_err(|e| MobileError::Internal {
        detail: e.to_string(),
    })?;
    // Checked app route references may also appear in layered configuration.
    // Do not let an overlay attach a saved destination-bound key elsewhere.
    config.providers.retain(|id, provider| {
        !matches!(provider.auth.as_ref(), Some(SecretRef::Secrets(slot))
            if slot.starts_with(crate::secrets::ROUTE_SLOT_PREFIX)
                && route_secret_slot(id, provider).is_none())
    });
    Ok(config)
}

/// Only an explicit declaration or a bundled entry with image input decides.
fn route_image_input(
    home: &AppHome,
    route: &str,
    model: &str,
) -> Result<MobileImageInput, MobileError> {
    let config = route_config(home)?;
    let provider = config.providers.get(route).ok_or_else(unknown_route)?;
    let entries = config
        .models
        .values()
        .filter(|entry| {
            entry.provider == route
                && (entry.id == model || entry.aliases.iter().any(|alias| alias == model))
        })
        .collect::<Vec<_>>();
    if entries
        .iter()
        .any(|entry| entry.capabilities.image_input == Some(false))
    {
        return Ok(MobileImageInput::Unsupported);
    }
    let declared = entries.iter().any(|entry| {
        entry.capabilities.image_input == Some(true)
            || entry.input_types.iter().any(|input| input == "image")
    });
    // A bundled entry without image input is no proof against the model.
    let bundled = || {
        entries.iter().all(|entry| entry.input_types.is_empty())
            && bundled_image_input(route, &provider.base_url, model)
    };
    Ok(if declared || bundled() {
        MobileImageInput::Supported
    } else {
        MobileImageInput::Unknown
    })
}

/// Window of a cloud model that neither the user nor the catalogue describes;
/// current cloud models have at least this much.
#[cfg(feature = "local-host")]
const UNKNOWN_CLOUD_WINDOW: u64 = 128_000;

/// Window of a model on an own server without a typed value. The same as the
/// runtime's `UNKNOWN_MODEL_CONTEXT_WINDOW_TOKENS`; without a value the
/// session would keep the window of the model it used before.
#[cfg(feature = "local-host")]
const UNKNOWN_LOCAL_WINDOW: u64 = 32_768;

/// Limits of `model` on an API route: the value typed by the user, then the
/// limits of the Foundry deployment (they also cap a typed value), then the
/// bundled catalogue. `None` only when the route or model is unknown.
///
/// Reads settings only. Takes no lock and makes no network call, because the
/// session asks before every model round.
#[cfg(feature = "local-host")]
pub(crate) fn route_model_limits(
    home: &AppHome,
    route_id: &str,
    model: &str,
) -> Option<harw_core::ActiveModelLimits> {
    if model.is_empty() {
        return None;
    }
    let config = route_config(home).ok()?;
    let provider = config.providers.get(route_id)?;
    // The map has no order of its own. The entry of the model itself wins.
    let mut listed = config
        .models
        .iter()
        .filter(|(_, entry)| {
            entry.provider == route_id
                && (entry.id == model || entry.aliases.iter().any(|alias| alias == model))
        })
        .collect::<Vec<_>>();
    listed.sort_by_key(|(key, entry)| (entry.id != model, *key));
    // The map keeps one entry per model id, also when two routes offer the
    // same model. The route's own file therefore comes first.
    let own = own_model_entry(home, route_id, model);
    let entries = own
        .iter()
        .chain(listed.into_iter().map(|(_, entry)| entry))
        .collect::<Vec<_>>();
    let typed = entries
        .iter()
        .find_map(|entry| entry.context_window.filter(|window| *window > 0));
    let max_output = entries.iter().find_map(|entry| entry.max_tokens);
    let reasoning = entries.iter().any(|entry| entry.reasoning);
    if provider.api == API_OPENAI_CHAT
        && let Some(limits) =
            harw_provider_http::azure_foundry_chat_token_limits(route_id, &provider.base_url, model)
    {
        let window = u64::from(limits.context_window);
        let most = u64::from(limits.max_output_tokens);
        return Some(harw_core::ActiveModelLimits {
            window_tokens: typed.map_or(window, |typed| typed.min(window)),
            max_output_tokens: Some(max_output.map_or(most, |own| own.min(most))),
            thinking: reasoning,
        });
    }
    // An own server has the window it was started with, not the vendor's.
    let local = provider.is_local();
    let catalog = if local {
        None
    } else {
        entries
            .iter()
            .map(|entry| entry.id.as_str())
            .chain([model])
            .find_map(catalog_limits)
    };
    let unknown = if local {
        UNKNOWN_LOCAL_WINDOW
    } else {
        UNKNOWN_CLOUD_WINDOW
    };
    Some(harw_core::ActiveModelLimits {
        window_tokens: typed
            .or(catalog
                .map(|entry| entry.window)
                .filter(|window| *window > 0))
            .unwrap_or(unknown),
        max_output_tokens: max_output.or(catalog.and_then(|entry| entry.max_output)),
        thinking: reasoning || catalog.is_some_and(|entry| entry.thinking),
    })
}

/// The model file the app keeps for exactly this route and model. A missing,
/// unusable or foreign file adds nothing.
#[cfg(feature = "local-host")]
fn own_model_entry(home: &AppHome, route_id: &str, model: &str) -> Option<harw_config::ModelToml> {
    let path = home
        .home()
        .join("models")
        .join(model_file_name(route_id, model));
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_ROUTE_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let entry: harw_config::ModelToml = toml::from_str(&text).ok()?;
    (entry.id == model && entry.provider == route_id).then_some(entry)
}

/// Limits of one bundled catalogue model.
#[cfg(feature = "local-host")]
#[derive(Clone, Copy)]
struct CatalogLimits {
    window: u64,
    max_output: Option<u64>,
    thinking: bool,
}

/// The bundled entry for `model`. The matching below mirrors
/// `harw-runtime/src/assembly.rs`; this crate has no direct dependency on it.
#[cfg(feature = "local-host")]
fn catalog_limits(model: &str) -> Option<CatalogLimits> {
    use harw_model_catalog::descriptor::{ReasoningSupport, bootstrap_descriptors};

    static CATALOG: std::sync::OnceLock<std::collections::HashMap<String, CatalogLimits>> =
        std::sync::OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        bootstrap_descriptors()
            .into_iter()
            .map(|entry| {
                (
                    entry.model.as_str().to_owned(),
                    CatalogLimits {
                        window: u64::from(entry.context_window),
                        max_output: entry.max_output_tokens.map(u64::from),
                        thinking: !matches!(entry.capabilities.reasoning, ReasoningSupport::None),
                    },
                )
            })
            .collect()
    });
    let key = match_catalog_key(catalog.keys().map(String::as_str), model)?;
    catalog.get(key).copied()
}

/// Lower case, without a provider prefix and without date or `-latest`
/// suffixes. Mirrors the runtime.
#[cfg(feature = "local-host")]
fn normalize_model_id(model_id: &str) -> String {
    let lowered = model_id.trim().to_ascii_lowercase();
    let mut id = lowered
        .rsplit_once('/')
        .map_or(lowered.as_str(), |(_, tail)| tail)
        .to_owned();
    loop {
        let before = id.len();
        if let Some(stripped) = id.strip_suffix("-latest") {
            id = stripped.to_owned();
        }
        // `@YYYYMMDD` or any other `@` version.
        if let Some((head, _)) = id.rsplit_once('@')
            && !head.is_empty()
        {
            id = head.to_owned();
        }
        // `-YYYY-MM-DD`. Only ASCII bytes match, so the cut is a character boundary.
        let bytes = id.as_bytes();
        let len = bytes.len();
        if len > 11 {
            let is_iso_date =
                bytes[len - 11..]
                    .iter()
                    .enumerate()
                    .all(|(index, byte)| match index {
                        0 | 5 | 8 => *byte == b'-',
                        _ => byte.is_ascii_digit(),
                    });
            if is_iso_date {
                id.truncate(len - 11);
            }
        }
        // `-YYYYMMDD` or `-YYMM`.
        let strip_numeric = id.rsplit_once('-').is_some_and(|(head, tail)| {
            !head.is_empty()
                && (tail.len() == 8 || tail.len() == 4)
                && tail.bytes().all(|byte| byte.is_ascii_digit())
        });
        if strip_numeric && let Some((head, _)) = id.rsplit_once('-') {
            id = head.to_owned();
        }
        if id.len() == before {
            return id;
        }
    }
}

/// `4.5` and `4-5` name the same version: every dot between two digits
/// becomes a dash. Mirrors the runtime.
#[cfg(feature = "local-host")]
fn version_dots_to_dashes(id: &str) -> String {
    let bytes = id.as_bytes();
    id.char_indices()
        .map(|(index, character)| {
            let between_digits = character == '.'
                && index > 0
                && bytes.get(index - 1).is_some_and(u8::is_ascii_digit)
                && bytes.get(index + 1).is_some_and(u8::is_ascii_digit);
            if between_digits { '-' } else { character }
        })
        .collect()
}

/// The catalogue key for a model id: exact, normalized, with dots as dashes,
/// then the longest key that is a prefix up to a separator. The smallest key
/// wins a tie, so the order of the map does not matter. Mirrors the runtime.
#[cfg(feature = "local-host")]
fn match_catalog_key<'a>(keys: impl Iterator<Item = &'a str>, model_id: &str) -> Option<&'a str> {
    let keys: Vec<&'a str> = keys.collect();
    if let Some(exact) = keys.iter().copied().find(|key| *key == model_id) {
        return Some(exact);
    }
    let wanted = normalize_model_id(model_id);
    if wanted.is_empty() {
        return None;
    }
    let wanted_dashed = version_dots_to_dashes(&wanted);
    let mut normalized_hit: Option<&'a str> = None;
    let mut dashed_hit: Option<&'a str> = None;
    let mut prefix_hit: Option<(usize, &'a str)> = None;
    for key in keys {
        let normalized = normalize_model_id(key);
        if normalized.is_empty() {
            continue;
        }
        if normalized == wanted {
            if normalized_hit.is_none_or(|current| key < current) {
                normalized_hit = Some(key);
            }
            continue;
        }
        let dashed = version_dots_to_dashes(&normalized);
        if dashed == wanted_dashed {
            if dashed_hit.is_none_or(|current| key < current) {
                dashed_hit = Some(key);
            }
            continue;
        }
        let at_boundary = wanted_dashed
            .strip_prefix(dashed.as_str())
            .is_some_and(|rest| rest.starts_with(['-', '.', ':', '@', '_', '[']));
        if at_boundary {
            let better = prefix_hit.is_none_or(|(len, current)| {
                normalized.len() > len || (normalized.len() == len && key < current)
            });
            if better {
                prefix_hit = Some((normalized.len(), key));
            }
        }
    }
    normalized_hit
        .or(dashed_hit)
        .or(prefix_hit.map(|(_, key)| key))
}

/// Whether the bundled catalogue lists `model` with image input for this route or for the
/// official endpoint behind it.
#[cfg(feature = "local-host")]
fn bundled_image_input(route: &str, base_url: &str, model: &str) -> bool {
    let official = match base_url.trim_end_matches('/') {
        "https://api.openai.com/v1" => Some("openai"),
        "https://api.anthropic.com/v1" => Some("anthropic"),
        _ => None,
    };
    harw_model_catalog::descriptor::bootstrap_descriptors()
        .iter()
        .any(|entry| {
            let provider = entry.provider.as_str();
            entry.model.as_str() == model
                && entry.capabilities.image_input
                && (provider == route || Some(provider) == official)
        })
}

/// The catalogue is only linked together with the on-device host.
#[cfg(not(feature = "local-host"))]
fn bundled_image_input(_route: &str, _base_url: &str, _model: &str) -> bool {
    false
}

/// Parses a route file and keeps it only when the app manages it.
fn read_route_file(path: &std::path::Path, stem: &str) -> Option<ProviderToml> {
    read_route_snapshot(path, stem).map(|(provider, _)| provider)
}

// Parse the exact bounded bytes used for compare-and-commit.
fn read_route_snapshot(path: &std::path::Path, stem: &str) -> Option<(ProviderToml, String)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_ROUTE_FILE_BYTES {
        return None;
    }
    let text = route_revision(path)?;
    let provider: ProviderToml = toml::from_str(&text).ok()?;
    let managed = check_id(stem).is_ok()
        && provider.name == stem
        && match &provider.auth {
            None => true,
            Some(SecretRef::Secrets(_)) => route_secret_slot(stem, &provider).is_some(),
            Some(_) => false,
        };
    managed.then_some((provider, text))
}

fn host_of(base_url: &str) -> String {
    base_url
        .parse::<http::Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

fn derive_kind(api: &str, base_url: &str) -> ProviderKind {
    match api {
        API_ANTHROPIC => ProviderKind::Anthropic,
        API_OPENAI_RESPONSES => ProviderKind::OpenAi,
        API_OPENAI_CHAT => {
            let host = host_of(base_url);
            if host.ends_with("openrouter.ai") {
                ProviderKind::OpenRouter
            } else if host.contains("dashscope") {
                ProviderKind::DashScope
            } else {
                ProviderKind::OpenAiCompatible
            }
        }
        _ => ProviderKind::OpenAiCompatible,
    }
}

#[cfg(not(feature = "app-provider-management"))]
fn discover_blocking(
    _id: &str,
    _provider: &ProviderToml,
    _key: Option<&str>,
) -> Result<ProviderValidation, MobileError> {
    Ok(outcome_only(
        ValidationOutcome::NotChecked,
        None,
        "provider validation needs the app-provider-management build",
    ))
}

#[cfg(feature = "app-provider-management")]
fn discover_blocking(
    id: &str,
    provider: &ProviderToml,
    key: Option<&str>,
) -> Result<ProviderValidation, MobileError> {
    ensure_outside_runtime()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| internal("could not start the validation runtime"))?;
    // Model discovery may issue several individually timed requests. Keep
    // the whole Mobile settings operation bounded before committing a route.
    Ok(runtime.block_on(discover_before(
        std::time::Duration::from_secs(30),
        discover(id, provider, key),
    )))
}

#[cfg(feature = "app-provider-management")]
async fn discover_before(
    deadline: std::time::Duration,
    probe: impl std::future::Future<Output = ProviderValidation>,
) -> ProviderValidation {
    tokio::time::timeout(deadline, probe)
        .await
        .unwrap_or_else(|_| {
            outcome_only(
                ValidationOutcome::Unreachable,
                None,
                "provider model discovery timed out",
            )
        })
}

#[cfg(feature = "app-provider-management")]
async fn discover(id: &str, provider: &ProviderToml, key: Option<&str>) -> ProviderValidation {
    use std::collections::HashSet;

    use harw_provider_http::discovery::{DiscoveryError, list_models};

    match list_models(id, provider, key).await {
        Ok(models) => {
            let mut seen = HashSet::new();
            let ids: Vec<String> = models
                .into_iter()
                .map(|model| model.id)
                .filter(|model| model.chars().count() <= MAX_MODEL_LEN)
                .filter(|model| seen.insert(model.clone()))
                .take(MAX_DISCOVERED_MODELS)
                .collect();
            ProviderValidation {
                outcome: ValidationOutcome::Valid,
                http_status: None,
                model_count: u32::try_from(ids.len()).unwrap_or(u32::MAX),
                models: ids.into_iter().take(MAX_LISTED_MODELS).collect(),
                detail: None,
                saved: false,
            }
        }
        Err(DiscoveryError::Auth { status, .. }) => outcome_only(
            ValidationOutcome::Rejected,
            Some(status),
            "the provider rejected the API key",
        ),
        Err(DiscoveryError::Api { status, .. }) => {
            let host = host_of(&provider.base_url);
            let official = host == "api.openai.com" || host == "api.anthropic.com";
            if matches!(status, 404 | 405 | 501) && !official {
                outcome_only(
                    ValidationOutcome::DiscoveryUnsupported,
                    Some(status),
                    "the provider does not list its models",
                )
            } else {
                outcome_only(
                    ValidationOutcome::Failed,
                    Some(status),
                    "the provider answered with an error",
                )
            }
        }
        Err(DiscoveryError::Network { .. }) => outcome_only(
            ValidationOutcome::Unreachable,
            None,
            "the provider could not be reached",
        ),
        Err(DiscoveryError::Decode { .. } | DiscoveryError::Unsupported { .. }) => outcome_only(
            ValidationOutcome::Failed,
            None,
            "the provider answered with an unexpected response",
        ),
    }
}

/// Builds the model provider of the active route.
#[cfg(feature = "local-host")]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_model_provider(
    home: &AppHome,
    resolver: &KeystoreSecretResolver,
) -> Result<Arc<dyn harw_core::ModelProvider>, MobileError> {
    let selection = home.active_route()?.ok_or_else(|| MobileError::Session {
        detail: "no active provider route".to_owned(),
    })?;
    build_model_provider_for_route(home, resolver, &selection)
}

/// Build against an in-memory route selection, never by rewriting config.toml.
#[cfg(feature = "local-host")]
pub(crate) fn build_model_provider_for_route(
    home: &AppHome,
    resolver: &KeystoreSecretResolver,
    selection: &(String, String),
) -> Result<Arc<dyn harw_core::ModelProvider>, MobileError> {
    if selection.1.is_empty() {
        return Err(MobileError::Session {
            detail: "no active model".into(),
        });
    }
    let mut config = route_config(home)?;
    let active = config
        .providers
        .get(&selection.0)
        .ok_or_else(unknown_route)?;
    // The Android "without streaming" switch covers the whole route.
    // Keep imported model preferences on disk so turning it off restores
    // their previous behavior, including aliases and provider defaults.
    if active.stream == Some(false) {
        for model in config
            .models
            .values_mut()
            .filter(|model| model.provider == selection.0)
        {
            model.stream = None;
        }
    }
    config.harness.default_provider = Some(selection.0.clone());
    config.harness.default_model = Some(selection.1.clone());
    // The HTTP backend knows the final endpoint for each credential attempt.
    harw_provider_http::build_device_chat_provider(&config, home.home(), resolver)
        .map(Arc::from)
        .map_err(|e| MobileError::Internal {
            detail: e.to_string(),
        })
}

#[cfg(all(test, feature = "local-host"))]
#[test]
fn xai_reply_policy_follows_the_route_including_user_named_destinations() {
    use harw_provider_http::is_direct_xai;

    for api in [API_OPENAI_CHAT, API_OPENAI_RESPONSES] {
        assert!(!is_direct_xai(api, "http://127.0.0.1:8080/v1"));
        assert!(is_direct_xai(api, "https://api.x.ai/v1/"));
        assert!(is_direct_xai(api, "https://api.x.ai:443/v1/"));
        for url in [
            "https://api.x.ai/./v1",
            "https://api.x.ai:0443/v1",
            "https://api.x.ai./v1",
        ] {
            assert!(check_base_url(url, ProviderKind::OpenAiCompatible).is_ok());
            assert!(harw_provider_http::validate_endpoint(url).is_ok());
            assert!(is_direct_xai(api, url));
            for kind in [ProviderKind::OpenAi, ProviderKind::OpenAiCompatible] {
                assert!(provider_is_direct_xai(kind, url.to_owned()));
            }
        }
        for url in [
            "https://api.x.ai:8443/v1",
            "https://api.x.ai/v2",
            "https://api.x.ai/v1?query",
            "https://api.x.ai/v1#fragment",
            "https://api.x.ai.example.org/v1",
            "https://api.x.ai@127.0.0.1/v1",
            "https://api.x.ai/other/v1",
            "invalid URL",
            "https://user@api.x.ai/v1",
            "http://api.x.ai/v1",
        ] {
            assert!(!is_direct_xai(api, url));
            assert!(!provider_is_direct_xai(
                ProviderKind::OpenAiCompatible,
                url.to_owned()
            ));
        }
        assert!(!is_direct_xai(api, "https://api.x.ai.invalid/v1"));
        assert!(!is_direct_xai(api, "https://example.invalid/v1"));
    }
    assert!(!is_direct_xai("anthropic-messages", "https://api.x.ai/v1"));
    assert!(!provider_is_direct_xai(
        ProviderKind::Anthropic,
        "https://api.x.ai/v1".into()
    ));
    assert!(provider_is_direct_xai(
        ProviderKind::OpenAi,
        "https://API.X.AI:443/V1/".into()
    ));
}

/// Replace only the value of the top-level setting, or remove its line for
/// `None`. Aliases, transport options, nested tables and other comments in
/// imported profiles stay intact.
fn edit_model_context(
    mut source: String,
    route_id: &str,
    model: &str,
    window: Option<u64>,
) -> Result<String, MobileError> {
    #[derive(serde::Deserialize)]
    struct Identity {
        id: String,
        provider: String,
        context_window: Option<toml::Spanned<i64>>,
    }

    let existing: Identity =
        toml::from_str(&source).map_err(|_| internal("the model file is invalid"))?;
    if existing.id != model || existing.provider != route_id {
        return Err(internal("the model file belongs to a different model"));
    }
    let uneditable = || internal("the model context window cannot be edited");
    // A byte order mark belongs to no line.
    let start = if source.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let span = existing.context_window.map(|value| value.span());
    if span
        .as_ref()
        .is_some_and(|span| source.get(span.clone()).is_none())
    {
        return Err(uneditable());
    }
    let Some(window) = window else {
        let Some(span) = span else {
            return Ok(source);
        };
        let line = source[..span.start].rfind('\n').map_or(start, |at| at + 1);
        let end = source[span.end..]
            .find('\n')
            .map_or(source.len(), |at| span.end + at + 1);
        source.replace_range(line..end, "");
        let left: Identity = toml::from_str(&source).map_err(|_| uneditable())?;
        if left.context_window.is_some() || left.id != model || left.provider != route_id {
            return Err(uneditable());
        }
        return Ok(source);
    };
    if let Some(span) = span {
        source.replace_range(span, &window.to_string());
    } else {
        // Appending at EOF could accidentally write into a nested table.
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        source.insert_str(start, &format!("context_window = {window}{newline}"));
    }
    Ok(source)
}

/// File name of a model below `models/` of the app home.
fn model_file_name(route_id: &str, model: &str) -> String {
    let safe: String = format!("{route_id}--{model}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.toml")
}

/// What happens to the stored context window of a route's models.
#[derive(Clone, Copy)]
enum WindowChange {
    Keep,
    Set(u64),
    Clear,
}

impl ProviderStore {
    fn model_file(&self, route_id: &str, model: &str) -> std::path::PathBuf {
        self.home
            .home()
            .join("models")
            .join(model_file_name(route_id, model))
    }

    /// Writes missing model files without a context window: a missing value
    /// means automatic, and the chat then uses the known limits of the model.
    /// Existing files change only when the window is set or cleared.
    fn ensure_model_files(
        &self,
        route_id: &str,
        provider: &ProviderToml,
        change: WindowChange,
    ) -> Result<(), MobileError> {
        let keep = matches!(change, WindowChange::Keep);
        let window = match change {
            WindowChange::Set(tokens) => Some(tokens),
            WindowChange::Keep | WindowChange::Clear => None,
        };
        crate::home::create_private_dir(&self.home.home().join("models"))?;
        // The new text of each file; `None` leaves it as it is.
        let mut prepared = std::collections::BTreeMap::new();
        for model in &provider.models {
            let path = self.model_file(route_id, model);
            // Different model IDs can have identical file names after escaping.
            // Preflight every edit before replacing even the first model file.
            if prepared.contains_key(&path) {
                if !keep {
                    return Err(internal("model file names overlap"));
                }
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ if keep => continue,
                Ok(meta) if meta.is_file() && meta.len() <= MAX_ROUTE_FILE_BYTES => {
                    let source = std::fs::read_to_string(&path)
                        .map_err(|_| internal("could not read the model file"))?;
                    let edited = edit_model_context(source.clone(), route_id, model, window)?;
                    prepared.insert(path, (edited != source).then_some(edited));
                    continue;
                }
                _ => return Err(internal("the model file is not accessible")),
            }
            if matches!(change, WindowChange::Clear) {
                prepared.insert(path, None);
                continue;
            }
            let mut table = toml::Table::new();
            table.insert("id".into(), toml::Value::String(model.clone()));
            table.insert("provider".into(), toml::Value::String(route_id.to_owned()));
            if let Some(tokens) = window {
                let tokens = i64::try_from(tokens)
                    .map_err(|_| internal("the model context window is too large"))?;
                table.insert("context_window".into(), toml::Value::Integer(tokens));
            }
            #[cfg(feature = "app-provider-management")]
            if provider.api == API_OPENAI_CHAT
                && harw_provider_http::is_azure_foundry_chat(route_id, &provider.base_url)
                && harw_provider_http::azure_foundry_vision_deployments()
                    .any(|id| model.eq_ignore_ascii_case(id))
            {
                table.insert(
                    "input_types".into(),
                    toml::Value::Array(vec![
                        toml::Value::String("text".into()),
                        toml::Value::String("image".into()),
                    ]),
                );
            }
            let rendered =
                toml::to_string(&table).map_err(|_| internal("could not render the model file"))?;
            prepared.insert(path, Some(rendered));
        }
        for (path, text) in prepared {
            let Some(text) = text else { continue };
            let saved = write_private_atomic(&path, text.as_bytes());
            // Seeding missing model files after a route save is best effort.
            if !keep {
                saved?;
            }
        }
        Ok(())
    }
}

/// Marker in the app home: the guessed windows have been removed.
const WINDOW_MARKER: &str = ".model-windows-v1";

/// The window earlier versions wrote for every new model without knowing it.
const GUESSED_WINDOW: i64 = 128_000;

/// Removes, once per app home, the windows earlier versions only guessed.
///
/// A 128,000 typed by the user into a file that holds nothing else cannot be
/// told apart and becomes automatic too. The marker also protects a value
/// typed later. Never waits: a route save holds the lock during its network
/// check, and the next opening tries again. The caller must not hold
/// [`ROUTE_WRITES`].
pub(crate) fn migrate_guessed_windows(home: &AppHome) {
    let marker = home.home().join(WINDOW_MARKER);
    if marker.exists() {
        return;
    }
    let _guard = match ROUTE_WRITES.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    if !marker.exists() && remove_guessed_windows(home).is_ok() {
        // Without the marker the next opening looks again.
        let _ = write_private_atomic(&marker, b"");
    }
}

/// Removes [`GUESSED_WINDOW`] from model files that hold nothing but
/// generated settings. Every other file stays as it is.
fn remove_guessed_windows(home: &AppHome) -> Result<(), MobileError> {
    let unreadable = |_: std::io::Error| internal("could not read the model files");
    let entries = match std::fs::read_dir(home.home().join("models")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(unreadable(error)),
    };
    for entry in entries {
        let path = entry.map_err(unreadable)?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let meta = std::fs::symlink_metadata(&path).map_err(unreadable)?;
        if !meta.is_file() || meta.len() > MAX_ROUTE_FILE_BYTES {
            continue;
        }
        let bytes = std::fs::read(&path).map_err(unreadable)?;
        let Ok(source) = String::from_utf8(bytes) else {
            continue;
        };
        let Some((route_id, model)) = guessed_window_owner(&source) else {
            continue;
        };
        let expected = model_file_name(&route_id, &model);
        if path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
            continue;
        }
        let edited = edit_model_context(source, &route_id, &model, None)?;
        write_private_atomic(&path, edited.as_bytes())?;
    }
    Ok(())
}

/// `(provider, id)` of a model file that only holds generated settings and
/// the guessed window; `None` for any other file.
fn guessed_window_owner(source: &str) -> Option<(String, String)> {
    if source.contains('#') {
        return None;
    }
    let table: toml::Table = toml::from_str(source).ok()?;
    let generated = table.keys().all(|key| {
        matches!(
            key.as_str(),
            "id" | "provider" | "context_window" | "input_types"
        )
    });
    let types = table.get("input_types").is_none_or(|value| {
        value.as_array().is_some_and(|types| {
            types
                .iter()
                .map(toml::Value::as_str)
                .eq([Some("text"), Some("image")])
        })
    });
    if !generated || !types || table.get("context_window")?.as_integer() != Some(GUESSED_WINDOW) {
        return None;
    }
    Some((
        table.get("provider")?.as_str()?.to_owned(),
        table.get("id")?.as_str()?.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::route_target_slot;
    use crate::secrets::test_support::MemoryKeystore;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn route(id: &str, kind: ProviderKind, url: &str, model: &str) -> ProviderRoute {
        ProviderRoute {
            id: id.to_owned(),
            kind,
            base_url: url.to_owned(),
            default_model: model.to_owned(),
            has_secret: false,
            active: false,
        }
    }

    type StoreFixture = (tempfile::TempDir, Arc<MemoryKeystore>, Arc<ProviderStore>);

    fn store() -> Result<StoreFixture, Box<dyn std::error::Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let keystore = MemoryKeystore::new();
        let files = dir.path().to_str().ok_or("non-utf8 temp path")?.to_owned();
        let store = ProviderStore::new(files, keystore.clone())?;
        Ok((dir, keystore, store))
    }

    fn catalog_route(id: &str) -> ProviderRoute {
        route(id, ProviderKind::OpenAiCompatible, "https://catalog.invalid/v1", "default")
    }

    fn rotate_catalog_key(store: &ProviderStore, id: &str, byte: u8) -> Result<(), MobileError> {
        let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let prepared = store
            .prepare(&catalog_route(id), &[byte], &store.read_all()?)
            .map_err(|detail| MobileError::Session { detail })?;
        store.persist_prepared(prepared)
    }

    fn catalog_response() -> ProviderValidation {
        ProviderValidation {
            outcome: ValidationOutcome::Valid,
            http_status: None,
            model_count: 1,
            models: vec!["discovered".into()],
            detail: None,
            saved: false,
        }
    }

    fn assert_stale_catalog(result: ProviderValidation) {
        assert_eq!(
            result,
            invalid_route("provider changed during model discovery; refresh again".into())
        );
    }

    #[test]
    fn catalog_rejects_two_rotations_even_when_the_route_bytes_return() -> TestResult {
        let (dir, keystore, reader) = store()?;
        let writer =
            ProviderStore::new(dir.path().to_str().ok_or("profile path")?.into(), keystore)?;
        let id = "catalog-aba";
        rotate_catalog_key(&writer, id, b'a')?;
        let path = reader.route_path(id);
        let before = std::fs::read(&path)?;
        let result = reader.refresh_catalog_with(id, |_, _, key| {
            assert!(key.is_some());
            rotate_catalog_key(&writer, id, b'b')?;
            rotate_catalog_key(&writer, id, b'c')?;
            assert!(route_revision(&path).is_some_and(|text| text.as_bytes() == before.as_slice()));
            Ok(catalog_response())
        })?;
        assert_stale_catalog(result);
        assert!(std::fs::read(path)? == before);
        assert_eq!(writer.route_models(id.into())?, ["default"]);
        assert!(!reader.model_file(id, "discovered").exists());
        Ok(())
    }

    #[test]
    fn catalog_discards_a_late_rejection_after_same_slot_replacement() -> TestResult {
        let (_dir, _keys, reader) = store()?;
        let id = "catalog-rejection";
        rotate_catalog_key(&reader, id, b'a')?;
        let result = reader.refresh_catalog_with(id, |id, provider, _| {
            let _guard = ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
            let slot = route_secret_slot(id, provider).ok_or_else(unknown_route)?;
            reader
                .secrets
                .store(slot, Zeroizing::new(vec![b'b']))
                .map_err(secret_failure)?;
            Ok(outcome_only(ValidationOutcome::Rejected, Some(401), "denied"))
        })?;
        assert_stale_catalog(result);
        Ok(())
    }

    #[test]
    fn catalog_preserves_newer_edits_and_does_not_recreate_deleted_routes() -> TestResult {
        let (_dir, _keys, reader) = store()?;
        let id = "catalog-edits";
        reader.import_route(catalog_route(id), vec![])?;
        assert_stale_catalog(reader.refresh_catalog_with(id, |_, _, key| {
            assert!(key.is_none());
            reader.set_route_models(id.into(), vec!["manual".into()])?;
            Ok(catalog_response())
        })?);
        assert_eq!(reader.route_models(id.into())?, ["manual"]);
        assert_stale_catalog(reader.refresh_catalog_with(id, |_, _, _| {
            reader.delete_route(id.into())?;
            Ok(catalog_response())
        })?);
        assert!(!reader.route_path(id).exists());
        assert!(!reader.model_file(id, "discovered").exists());
        let missing = reader.refresh_catalog_with(id, |_, _, _| Err(internal("unexpected probe")));
        assert!(matches!(missing, Err(MobileError::Session { .. })));
        Ok(())
    }

    #[test]
    fn catalog_accepts_other_slot_changes_and_writes_only_the_selected_home() -> TestResult {
        let (_dir, _keys, reader) = store()?;
        let (_other_dir, _other_keys, other) = store()?;
        let id = "catalog-scope";
        rotate_catalog_key(&reader, id, b'a')?;
        other.import_route(catalog_route(id), vec![])?;
        let result = reader.refresh_catalog_with(id, |_, _, _| {
            rotate_catalog_key(&reader, "catalog-other", b'b')?;
            Ok(catalog_response())
        })?;
        assert!(result.saved);
        assert_eq!(reader.route_models(id.into())?, ["default", "discovered"]);
        assert_eq!(reader.route_models("catalog-other".into())?, ["default"]);
        assert_eq!(other.route_models(id.into())?, ["default"]);
        Ok(())
    }

    #[test]
    fn catalog_current_failures_are_distinct_and_never_saved() -> TestResult {
        let (_dir, _keys, reader) = store()?;
        let id = "catalog-errors";
        reader.import_route(catalog_route(id), vec![])?;
        for (outcome, status) in [
            (ValidationOutcome::Rejected, Some(403)),
            (ValidationOutcome::DiscoveryUnsupported, Some(405)),
            (ValidationOutcome::NotChecked, None),
            (ValidationOutcome::Unreachable, None),
            (ValidationOutcome::Failed, None),
        ] {
            let expected = outcome_only(outcome, status, "synthetic");
            let actual = reader.refresh_catalog_with(id, |_, _, _| Ok(expected.clone()))?;
            assert_eq!(actual, expected);
        }
        assert_eq!(reader.route_models(id.into())?, ["default"]);
        Ok(())
    }

    #[test]
    #[cfg(feature = "app-provider-management")]
    fn adapter_selection_is_single_use_and_revocable() -> TestResult {
        use super::adapter::{AdapterCapability::*, AdapterManifest, SelectionError};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Refused(AtomicUsize);
        impl super::adapter::ReviewedSelection for Refused {
            fn take_selection(&self) -> Result<super::content::ContentFrame, SelectionError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(SelectionError::Unavailable)
            }
        }
        let (_dir, _keys, store) = store()?;
        let grants = vec![TranslateContent, ReviewedSelection];
        let session = store.register_app_adapter(AdapterManifest {
            app_id: "dev.harw.fixture".into(),
            contract_version: 1,
            requested: grants.clone(),
        }, grants)?;
        assert!(matches!(session.prepare_chat("test".into()), Err(MobileError::Denied { .. })));
        let selection = Arc::new(Refused(AtomicUsize::new(0)));
        session.offer_selection(selection.clone())?;
        assert!(session.offer_selection(selection.clone()).is_err());
        let prepare = || session.prepare_selection(super::content::ContentSource::Passage,
            "en".into(), "de".into());
        assert!(prepare().is_err());
        assert!(prepare().is_err());
        session.offer_selection(selection.clone())?;
        session.revoke();
        session.revoke();
        assert!(matches!(prepare(), Err(MobileError::Revoked)));
        assert!(session.capabilities().is_empty());
        assert_eq!(selection.0.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn application_model_choices_use_existing_provider_store_and_survive_reopen() -> TestResult {
        let (dir, keys, store) = store()?;
        for (id, url) in [
            ("first", "https://first.example.invalid/v1"),
            ("second", "https://second.example.invalid/v1"),
        ] {
            store.import_route(route(id, ProviderKind::OpenAiCompatible, url, "shared"), Vec::new())?;
            store.set_route_models(id.into(), vec!["shared".into(), "org/model".into()])?;
        }
        let catalog = store.app_model_catalog()?;
        for provider in ["first", "second"] {
            assert!(catalog.iter().any(|entry| entry.provider == provider
                && entry.models.contains(&"org/model".to_owned())));
        }
        let first = AppModelChoice::Exact {provider:"first".into(),model:"shared".into()};
        let second = AppModelChoice::Exact {provider:"second".into(),model:"shared".into()};
        store.set_app_model_assignment(AppFunction::Chat, first.clone())?;
        store.set_app_model_assignment(AppFunction::Translation, second.clone())?;
        let reopened = ProviderStore::new(dir.path().to_str().ok_or("profile path")?.to_owned(),keys)?;
        assert_eq!(reopened.app_model_assignment(AppFunction::Chat)?.selection,first);
        assert_eq!(reopened.app_model_assignment(AppFunction::Translation)?.selection,second);
        reopened.delete_route("second".into())?;
        let missing = reopened.app_model_assignment(AppFunction::Translation)?;
        assert!(missing.unavailable);
        assert_eq!(missing.selection,second);
        assert!(missing.provider.is_none());
        assert_eq!(reopened.app_model_assignment(AppFunction::Chat)?.provider.as_deref(),Some("first"));
        Ok(())
    }

    #[test]
    fn external_document_compiler_keeps_owner_and_role_exact_and_never_uses_local_api() -> TestResult {
        let(_dir,_keys,store)=store()?;
        let provider="chatgpt-plan".to_owned();let account="a".repeat(64);let model="gpt-fixture".to_owned();
        let selection=AppModelChoice::External{provider:provider.clone(),account:account.clone(),model:model.clone()};
        for role in [AppFunction::Chat,AppFunction::Translation,AppFunction::Terminology,AppFunction::Continuity,AppFunction::Verification]{
            let saved=store.set_app_model_assignment(role,selection.clone())?;
            assert!(saved.unavailable && saved.provider.is_none() && saved.model.is_none());
            assert_eq!(saved.selection,selection);
        }
        let frame=||LocalPageFrame{surface:"fixture-tab".into(),navigation:"fixture-visit".into(),epoch:1,revision:1,
            literals:(1..=80).map(|id|LocalPageLiteral{id,group:id,role:LocalPageRole::Prose,text:format!("Synthetic {id}")}).collect()};
        let prepare=||store.prepare_external_document_translation(provider.clone(),account.clone(),model.clone(),"und".into(),"de".into(),frame());
        assert!(store.prepare_local_document_translation("und".into(),"de".into(),frame()).is_err());
        assert!(store.prepare_external_document_translation(provider.clone(),"b".repeat(64),model.clone(),"und".into(),"de".into(),frame()).is_err());
        let permit=prepare()?;
        assert_eq!(permit.review().planned_requests,1);
        assert_eq!(permit.progress().phase,DocumentPhase::Prepared);
        let batch=permit.take_confirmed_batch(frame(),0)?;
        assert_eq!(permit.progress().tasks[0].phase,DocumentTaskPhase::Running);
        assert_eq!(batch.count,80);
        assert!(batch.input_json.contains("Synthetic 1") && !batch.input_json.contains("fixture-tab") && !batch.input_json.contains(&account));
        let answer=serde_json::json!({"values":(1..=80).map(|i|format!("Text {i}")).collect::<Vec<_>>()}).to_string();
        permit.accept_batch(frame(),0,answer.clone(),100)?;
        assert_eq!(permit.progress().tasks[0].phase,DocumentTaskPhase::Validated);
        let generated = permit.finish_confirmed(frame())?;
        assert_eq!(permit.take_if_current(frame(), generated)?.len(),80);
        assert!(permit.take_if_current(frame(), generated).is_err());
        assert_eq!(permit.progress().phase,DocumentPhase::Compiled);
        assert!(permit.finish_confirmed(frame()).is_err());
        for mutation in 0..12 {
            let pending = prepare()?;
            pending.take_confirmed_batch(frame(), 0)?;
            pending.accept_batch(frame(), 0, answer.clone(), 100)?;
            let revision = pending.finish_confirmed(frame())?;
            let mut probe = frame();
            match mutation {
                0 => probe.surface.push('!'),
                1 => probe.navigation.push('!'),
                2 => probe.epoch += 1,
                3 => probe.revision += 1,
                4 => probe.literals[1].id += 1,
                5 => probe.literals[1].group += 1,
                6 => probe.literals[1].role = LocalPageRole::Heading,
                7 => probe.literals[1].text.push('!'),
                8 => probe.literals.swap(0, 1),
                9 => { probe.literals.pop(); }
                10 => pending.cancel(),
                _ => {
                    store.set_app_model_assignment(AppFunction::Translation, AppModelChoice::Disabled)?;
                    store.set_app_model_assignment(AppFunction::Translation, selection.clone())?;
                }
            }
            assert!(pending.take_if_current(probe, revision).is_err());
            assert!(pending.take_if_current(frame(), revision).is_err());
        }
        let stale=prepare()?;
        store.set_app_model_assignment(AppFunction::Translation,AppModelChoice::Disabled)?;
        store.set_app_model_assignment(AppFunction::Translation,selection.clone())?;
        assert!(stale.take_confirmed_batch(frame(),0).is_err());
        let changed=prepare()?;
        let mut wrong=frame();wrong.literals[0].text="Changed".into();
        assert!(changed.take_confirmed_batch(wrong,0).is_err());
        let malformed=prepare()?;
        malformed.take_confirmed_batch(frame(),0)?;
        assert!(malformed.accept_batch(frame(),0,"{\"values\":[\"one\"]}".into(),1).is_err());
        assert!(malformed.accept_batch(frame(),0,answer,100).is_err());
        Ok(())
    }

    #[test]
    fn external_chat_is_exact_role_pinned_one_shot_and_no_native_route()->TestResult{
        let(_dir,_keys,store)=store()?;
        let provider="chatgpt-plan".to_owned();let account="b".repeat(64);let model="fixture".to_owned();
        let selection=AppModelChoice::External{provider:provider.clone(),account:account.clone(),model:model.clone()};
        let prepare=||store.prepare_external_chat(provider.clone(),account.clone(),model.clone(),"hello".into());
        store.set_app_model_assignment(AppFunction::Translation,selection.clone())?;
        assert!(prepare().is_err());
        store.set_app_model_assignment(AppFunction::Chat,selection.clone())?;
        assert!(store.prepare_local_chat("hello".into()).is_err());
        let approved=prepare()?;
        assert!(!approved.is_current("hello".into()));
        let request=approved.take_confirmed("hello".into())?;
        assert_eq!(request.prompt,"hello");
        assert!(approved.is_current("hello".into()));
        assert!(!approved.is_current("different".into()));
        assert_eq!(approved.finish_confirmed("hello".into(),"reply".into(),10)?,"reply");
        assert!(approved.finish_confirmed("hello".into(),"reply".into(),10).is_err());
        let stale=prepare()?;
        store.set_app_model_assignment(AppFunction::Chat,AppModelChoice::Disabled)?;
        store.set_app_model_assignment(AppFunction::Chat,selection)?;
        assert!(stale.take_confirmed("hello".into()).is_err());
        Ok(())
    }

    /// One route `mine`; each model file gets `declared` appended.
    fn image_store(
        base_url: &str,
        models: &[(&str, &str)],
    ) -> Result<StoreFixture, Box<dyn std::error::Error + Send + Sync>> {
        let (dir, keystore, store) = store()?;
        let (first, _) = models.first().ok_or("no model")?;
        store.import_route(
            route("mine", ProviderKind::OpenAiCompatible, base_url, first),
            Vec::new(),
        )?;
        store.set_route_models(
            "mine".into(),
            models.iter().map(|(id, _)| (*id).to_owned()).collect(),
        )?;
        for (id, declared) in models {
            let path = store.model_file("mine", id);
            let source = std::fs::read_to_string(&path)?;
            std::fs::write(&path, format!("{source}{declared}\n"))?;
        }
        Ok((dir, keystore, store))
    }

    #[test]
    fn image_input_follows_the_model_the_chat_uses() -> TestResult {
        use MobileImageInput::{Supported, Unknown, Unsupported};

        let (_dir, _keystore, store) = image_store(
            "https://images.example.com/v1",
            &[
                ("blind", "[capabilities]\nimage_input = false"),
                ("seeing", "[capabilities]\nimage_input = true"),
                ("listed", "input_types = [\"text\", \"image\"]"),
                ("text-only", "input_types = [\"text\"]"),
                ("plain", ""),
            ],
        )?;
        // No route is active yet.
        assert_eq!(store.chat_image_input(None, None)?, Unknown);
        for (model, expected) in [
            ("blind", Unsupported),
            ("seeing", Supported),
            ("listed", Supported),
            ("text-only", Unknown),
            ("plain", Unknown),
        ] {
            assert_eq!(
                store.chat_image_input(None, Some(format!("mine/{model}")))?,
                expected,
                "{model}"
            );
        }
        assert!(
            store
                .chat_image_input(None, Some("mine/removed".into()))
                .is_err()
        );

        // An existing chat uses its own model, not the passed selection.
        store.set_chat_model("sess-bound".into(), Some("mine/blind".into()))?;
        let passed = || Some("mine/seeing".to_owned());
        assert_eq!(
            store.chat_image_input(Some("sess-bound".into()), passed())?,
            Unsupported
        );
        assert_eq!(
            store.chat_image_input(Some("sess-free".into()), passed())?,
            Unknown
        );
        store.activate_route("mine".into(), "listed".into())?;
        assert_eq!(
            store.chat_image_input(Some("sess-free".into()), None)?,
            Supported
        );
        Ok(())
    }

    #[cfg(feature = "local-host")]
    #[test]
    fn a_bundled_entry_counts_only_for_its_provider_and_without_a_declaration() -> TestResult {
        use MobileImageInput::{Supported, Unknown};

        let official = "https://api.openai.com/v1";
        for (base_url, model, expected) in [
            (official, "gpt-5.4", Supported),
            (official, "gpt-5.2", Unknown),
            ("https://images.example.com/v1", "gpt-5.4", Unknown),
        ] {
            let (_dir, _keystore, store) = image_store(
                base_url,
                &[("gpt-5.4", ""), ("gpt-5.2", "input_types = [\"text\"]")],
            )?;
            assert_eq!(
                store.chat_image_input(None, Some(format!("mine/{model}")))?,
                expected,
                "{model} at {base_url}"
            );
        }
        Ok(())
    }

    #[test]
    fn changing_the_window_preserves_imported_chat_settings() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        let model = "grok-4.6";
        store.import_route(
            route(
                "xai",
                ProviderKind::OpenAiCompatible,
                "https://api.x.ai/v1",
                model,
            ),
            Vec::new(),
        )?;
        store.set_route_models("xai".into(), vec![model.into()])?;
        let path = store.model_file("xai", model);
        let source = r#"
id = "grok-4.6"
provider = "xai"
context_window = 32_768 # local override
max_tokens = 128
aliases = ["private-grok"]
stream = false
[rate_limit]
requests_per_minute = 3
"#;
        std::fs::write(&path, source)?;
        store.set_route_context_window("xai".into(), 128_000)?;
        let mut expected: toml::Table = toml::from_str(source)?;
        expected.insert("context_window".into(), toml::Value::Integer(128_000));
        let actual: toml::Table = toml::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(actual, expected);
        assert_eq!(
            std::fs::read_to_string(&path)?,
            source.replace("32_768", "128000")
        );
        let missing = source.replace("context_window = 32_768 # local override\n", "");
        let inserted = edit_model_context(missing.clone(), "xai", model, Some(128_000))?;
        assert_eq!(toml::from_str::<toml::Table>(&inserted)?, expected);
        assert!(inserted.ends_with(&missing));

        // Automatic removes exactly that line.
        store.clear_route_context_window("xai".into())?;
        assert_eq!(std::fs::read_to_string(&path)?, missing);
        assert_eq!(store.route_context_window("xai".into())?, None);
        store.clear_route_context_window("xai".into())?;
        assert_eq!(std::fs::read_to_string(&path)?, missing);
        std::fs::remove_file(&path)?;
        store.clear_route_context_window("xai".into())?;
        assert!(!path.exists());

        for bad in ["invalid =", "id = 'other'\nprovider = 'xai'"] {
            std::fs::write(&path, bad)?;
            assert!(
                store
                    .set_route_context_window("xai".into(), 64_000)
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path)?, bad);
        }
        std::fs::write(&path, source)?;
        store.set_route_models("xai".into(), vec![model.into(), "secondary".into()])?;
        std::fs::write(store.model_file("xai", "secondary"), "invalid =")?;
        assert!(
            store
                .set_route_context_window("xai".into(), 64_000)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path)?, source);
        Ok(())
    }

    #[cfg(feature = "local-host")]
    #[test]
    fn new_foundry_files_use_verified_windows_and_preserve_existing_files() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        let id = "azure-foundry-chat";
        let legacy = "Kimi-K3.1-Pro";
        let fresh = "DeepSeek-V4.1-Flash-1017";
        store.import_route(
            route(
                id,
                ProviderKind::OpenAiCompatible,
                "https://fixture.services.ai.azure.com/openai/v1",
                legacy,
            ),
            Vec::new(),
        )?;
        store.set_route_context_window(id.to_owned(), 128_000)?;
        store.set_route_models(id.to_owned(), vec![fresh.to_owned(), legacy.to_owned()])?;
        assert_eq!(store.route_context_window(id.to_owned())?, None);
        store.set_route_models(id.to_owned(), vec![legacy.to_owned(), fresh.to_owned()])?;
        assert_eq!(store.route_context_window(id.to_owned())?, Some(128_000));
        let window = |model: &str| {
            route_model_limits(store.home(), id, model).map(|limits| limits.window_tokens)
        };
        assert_eq!(window(fresh), Some(1_000_000));

        // The deployment caps a typed value, a smaller one stays.
        store.set_route_context_window(id.to_owned(), 2_000_000)?;
        assert_eq!(window(fresh), Some(1_000_000));
        store.set_route_context_window(id.to_owned(), 64_000)?;
        assert_eq!(window(fresh), Some(64_000));
        Ok(())
    }

    #[cfg(feature = "local-host")]
    #[test]
    fn model_limits_follow_the_typed_value_then_the_catalogue() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        for (id, url, models) in [
            (
                "cloud",
                "https://openrouter.ai/api/v1",
                [
                    "anthropic/claude-sonnet-5",
                    "grok-4.5-foo",
                    "acme-unknown-1",
                ],
            ),
            (
                "own",
                "http://127.0.0.1:9/v1",
                ["grok-4.5", "typed", "acme-unknown-1"],
            ),
        ] {
            store.import_route(
                route(id, ProviderKind::OpenAiCompatible, url, models[0]),
                Vec::new(),
            )?;
            store.set_route_models(id.into(), models.map(str::to_owned).to_vec())?;
        }
        let limits = |route: &str, model: &str| route_model_limits(store.home(), route, model);
        let window =
            |route: &str, model: &str| limits(route, model).map(|limits| limits.window_tokens);

        let sonnet = limits("cloud", "anthropic/claude-sonnet-5").ok_or("no limits")?;
        assert_eq!(sonnet.window_tokens, 1_000_000);
        assert_eq!(sonnet.max_output_tokens, Some(128_000));
        assert!(sonnet.thinking);
        assert_eq!(window("cloud", "grok-4.5-foo"), Some(500_000));
        assert_eq!(window("cloud", "acme-unknown-1"), Some(128_000));
        // An own server never gets the vendor's window.
        assert_eq!(window("own", "grok-4.5"), Some(32_768));
        assert_eq!(limits("missing", "grok-4.5"), None);
        assert_eq!(limits("cloud", ""), None);

        store.set_route_context_window("cloud".into(), 64_000)?;
        assert_eq!(window("cloud", "anthropic/claude-sonnet-5"), Some(64_000));
        std::fs::write(
            store.model_file("own", "typed"),
            "id = 'typed'\nprovider = 'own'\ncontext_window = 96000\nmax_tokens = 2048\nreasoning = true\naliases = ['mine']\n",
        )?;
        let typed = harw_core::ActiveModelLimits {
            window_tokens: 96_000,
            max_output_tokens: Some(2_048),
            thinking: true,
        };
        assert_eq!(limits("own", "typed"), Some(typed));
        assert_eq!(limits("own", "mine"), Some(typed));
        Ok(())
    }

    #[cfg(feature = "local-host")]
    #[test]
    fn two_routes_with_the_same_model_keep_their_own_limits() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        let model = "qwen3";
        for (id, url) in [
            ("cloud", "https://proxy.example.com/v1"),
            ("own", "http://127.0.0.1:9/v1"),
        ] {
            store.import_route(
                route(id, ProviderKind::OpenAiCompatible, url, model),
                Vec::new(),
            )?;
            store.set_route_models(id.into(), vec![model.into()])?;
        }
        let limits = |route: &str| route_model_limits(store.home(), route, model);
        let window = |route: &str| limits(route).map(|limits| limits.window_tokens);

        // A value typed for one route says nothing about the other one.
        store.set_route_context_window("own".into(), 96_000)?;
        assert_eq!(window("own"), Some(96_000));
        assert_eq!(window("cloud"), Some(128_000));
        store.clear_route_context_window("own".into())?;
        store.set_route_context_window("cloud".into(), 32_000)?;
        assert_eq!(window("cloud"), Some(32_000));
        assert_eq!(window("own"), Some(32_768));

        store.set_route_context_window("own".into(), 96_000)?;
        for (id, max_tokens, reasoning) in [("cloud", 1_024, true), ("own", 2_048, false)] {
            let path = store.model_file(id, model);
            let source = std::fs::read_to_string(&path)?;
            std::fs::write(
                &path,
                format!("{source}max_tokens = {max_tokens}\nreasoning = {reasoning}\n"),
            )?;
        }
        for (id, window_tokens, max_tokens, thinking) in [
            ("cloud", 32_000, 1_024, true),
            ("own", 96_000, 2_048, false),
        ] {
            assert_eq!(
                limits(id),
                Some(harw_core::ActiveModelLimits {
                    window_tokens,
                    max_output_tokens: Some(max_tokens),
                    thinking,
                }),
                "{id}"
            );
        }
        Ok(())
    }

    #[test]
    fn clearing_the_window_keeps_line_endings_and_other_lines() -> TestResult {
        let clear = |source: &str| edit_model_context(source.to_owned(), "xai", "m", None);
        assert_eq!(
            clear("id = 'm'\r\ncontext_window = 9000 # typed\r\nprovider = 'xai'\r\n")?,
            "id = 'm'\r\nprovider = 'xai'\r\n"
        );
        assert_eq!(
            clear("context_window = 9000\nid = 'm'\nprovider = 'xai'")?,
            "id = 'm'\nprovider = 'xai'"
        );
        assert_eq!(
            clear("id = 'm'\nprovider = 'xai'\ncontext_window = 9000")?,
            "id = 'm'\nprovider = 'xai'\n"
        );
        // A setting of the same name in a table is not the model's window.
        let nested = "id = 'm'\nprovider = 'xai'\n[other]\ncontext_window = 9000\n";
        assert_eq!(clear(nested)?, nested);
        assert!(clear("id = 'other'\nprovider = 'xai'\ncontext_window = 9000\n").is_err());
        Ok(())
    }

    #[test]
    fn only_guessed_windows_in_generated_files_are_removed() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        let models = store.home().home().join("models");
        remove_guessed_windows(store.home())?;
        std::fs::create_dir_all(&models)?;
        let generated =
            |id: &str| format!("context_window = 128000\nid = \"{id}\"\nprovider = \"xai\"\n");
        let images = "input_types = [\"text\", \"image\"]\n";
        let cleaned = [
            ("xai--plain.toml", generated("plain")),
            ("xai--a_b.toml", generated("a/b")),
            (
                "xai--seeing.toml",
                format!("{images}{}", generated("seeing")),
            ),
        ];
        let kept = [
            ("xai--extra.toml", generated("extra") + "max_tokens = 128\n"),
            (
                "xai--other.toml",
                generated("other").replace("128000", "64000"),
            ),
            ("xai--note.toml", generated("note") + "# mine\n"),
            (
                "xai--text.toml",
                generated("text") + "input_types = [\"text\"]\n",
            ),
            ("renamed.toml", generated("renamed")),
            ("xai--broken.toml", "context_window = 128000\nid =".into()),
        ];
        for (name, text) in cleaned.iter().chain(&kept) {
            std::fs::write(models.join(name), text)?;
        }
        remove_guessed_windows(store.home())?;
        for (name, text) in &cleaned {
            assert_eq!(
                std::fs::read_to_string(models.join(name))?,
                text.replace("context_window = 128000\n", ""),
                "{name}"
            );
        }
        for (name, text) in &kept {
            assert_eq!(&std::fs::read_to_string(models.join(name))?, text, "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_window_typed_after_the_migration_stays() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        store.import_route(
            route(
                "xai",
                ProviderKind::OpenAiCompatible,
                "https://api.x.ai/v1",
                "grok-4.6",
            ),
            Vec::new(),
        )?;
        write_private_atomic(&store.home().home().join(WINDOW_MARKER), b"")?;
        store.set_route_context_window("xai".into(), 128_000)?;
        migrate_guessed_windows(store.home());
        assert_eq!(store.route_context_window("xai".into())?, Some(128_000));
        Ok(())
    }

    #[test]
    fn id_validation() {
        for ok in ["a", "0", "my-route-1", &"a".repeat(32)] {
            assert!(check_id(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-a", "A", "a_b", "a.b", "a/b", "../x", &"a".repeat(33)] {
            assert!(check_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn url_validation() {
        let compat = ProviderKind::OpenAiCompatible;
        let cases: [(&str, ProviderKind, bool); 12] = [
            ("https://api.openai.com/v1/", ProviderKind::OpenAi, true),
            ("", ProviderKind::Anthropic, true),
            ("", compat, false),
            ("http://127.0.0.1:8080/v1", compat, true),
            ("http://localhost:11434/v1", compat, true),
            ("http://[::1]:8080/v1", compat, true),
            ("http://example.com/v1", compat, false),
            ("http://127.0.0.1/v1", ProviderKind::OpenAi, false),
            ("https://user@example.com/v1", compat, false),
            ("https://example.com/v1?x=1", compat, false),
            ("https://example.com/v1#frag", compat, false),
            ("ftp://example.com/v1", compat, false),
        ];
        for (url, kind, ok) in cases {
            assert_eq!(check_base_url(url, kind).is_ok(), ok, "{url}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
        assert!(check_base_url(&long, compat).is_err());
        assert_eq!(
            check_base_url("https://api.openai.com/v1/", ProviderKind::OpenAi)
                .ok()
                .as_deref(),
            Some("https://api.openai.com/v1")
        );
    }

    #[test]
    fn model_validation() {
        assert!(check_model("", true).is_ok());
        assert!(check_model("", false).is_err());
        assert!(check_model("qwen3-max", false).is_ok());
        assert!(check_model("a b", true).is_err());
        assert!(check_model("a\nb", true).is_err());
        assert!(check_model(&"m".repeat(257), true).is_err());
    }

    #[test]
    fn secret_validation() -> TestResult {
        assert!(clean_secret(b"  ").map_err(|e| e.to_string())?.is_none());
        let trimmed = clean_secret(b"  sk-1 \n").map_err(|e| e.to_string())?;
        assert_eq!(trimmed.as_deref().map(Vec::as_slice), Some(&b"sk-1"[..]));
        assert!(clean_secret(b"sk\r\n1").is_err());
        assert!(clean_secret(b"sk\x001").is_err());
        assert!(clean_secret(&[0xff, 0xfe]).is_err());
        assert!(clean_secret(&vec![b'a'; MAX_SECRET_INPUT_BYTES + 1]).is_err());
        Ok(())
    }

    #[test]
    fn rendered_toml_parses_with_secret_ref() -> TestResult {
        let clean = clean_route(&route("my-route", ProviderKind::OpenAi, "", "gpt-x"))
            .map_err(|e| e.to_string())?;
        let (text, provider) = render_route(&clean, true)?;
        let reparsed: ProviderToml = toml::from_str(&text)?;
        assert_eq!(reparsed.name, "my-route");
        assert_eq!(reparsed.api, API_OPENAI_RESPONSES);
        assert_eq!(reparsed.models, vec!["gpt-x".to_owned()]);
        assert!(matches!(
            provider.auth,
            Some(SecretRef::Secrets(ref slot)) if slot == "route-my-route"
        ));
        let (_, without) = render_route(&clean, false)?;
        assert!(without.auth.is_none());
        Ok(())
    }

    #[test]
    fn kind_derivation() {
        assert_eq!(
            derive_kind(API_ANTHROPIC, "https://x.test"),
            ProviderKind::Anthropic
        );
        assert_eq!(
            derive_kind(API_OPENAI_RESPONSES, "https://x.test"),
            ProviderKind::OpenAi
        );
        assert_eq!(
            derive_kind(API_OPENAI_CHAT, "https://openrouter.ai/api/v1"),
            ProviderKind::OpenRouter
        );
        assert_eq!(
            derive_kind(API_OPENAI_CHAT, "https://dashscope-intl.aliyuncs.com/x"),
            ProviderKind::DashScope
        );
        assert_eq!(
            derive_kind(API_OPENAI_CHAT, "http://127.0.0.1:1/v1"),
            ProviderKind::OpenAiCompatible
        );
    }

    #[test]
    fn defaults_table() {
        assert!(
            provider_defaults(ProviderKind::OpenAiCompatible)
                .base_url
                .is_empty()
        );
        assert_eq!(
            provider_defaults(ProviderKind::DashScope).suggested_model,
            "qwen3-max"
        );
        assert!(provider_defaults(ProviderKind::Anthropic).secret_required);
    }

    #[cfg(feature = "app-provider-management")]
    #[tokio::test]
    async fn whole_discovery_timeout_cannot_commit_a_provider_route() -> TestResult {
        let timed_out = discover_before(
            std::time::Duration::ZERO,
            std::future::pending::<ProviderValidation>(),
        )
        .await;
        assert_eq!(timed_out.outcome, ValidationOutcome::Unreachable);
        assert!(timed_out.models.is_empty());
        assert!(!timed_out.saved);
        assert!(!persists(timed_out.outcome));

        let reply = outcome_only(ValidationOutcome::Rejected, Some(401), "fixture rejection");
        let rejected = discover_before(std::time::Duration::ZERO, std::future::ready(reply)).await;
        assert_eq!(rejected.outcome, ValidationOutcome::Rejected);
        assert_eq!(rejected.http_status, Some(401));
        Ok(())
    }

    #[test]
    fn replacing_an_xai_credential_preserves_the_existing_chat_route() -> TestResult {
        let (_dir, _, store) = store()?;
        let route = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let (_, mut previous) = render_route(&clean_route(&route)?, true)?;
        previous.stream = Some(false);
        previous.auth_header = Some("bearer".to_owned());
        previous.request_timeout_secs = Some(245);
        previous.max_concurrency = Some(2);
        previous.models.push("grok-3-mini".to_owned());
        previous.api_key = Some("legacy-test-credential".to_owned());
        previous.headers.insert(
            "Authorization".to_owned(),
            "header-test-credential".to_owned(),
        );
        previous
            .headers
            .insert("X-Client-Mode".to_owned(), "chat".to_owned());
        let prepared = store.prepare(
            &route,
            b"new-test-credential",
            &[(route.id.clone(), previous)],
        )?;
        let saved: ProviderToml = toml::from_str(&prepared.text)?;
        assert_eq!(saved.stream, Some(false));
        assert_eq!(saved.auth_header.as_deref(), Some("bearer"));
        assert_eq!(saved.request_timeout_secs, Some(245));
        assert_eq!(saved.max_concurrency, Some(2));
        assert_eq!(saved.models, ["grok-4.6", "grok-3-mini"]);
        assert!(saved.api_key.is_none());
        assert!(!saved.headers.contains_key("Authorization"));
        assert_eq!(
            saved.headers.get("X-Client-Mode").map(String::as_str),
            Some("chat")
        );
        assert_eq!(
            route_secret_slot("xai", &saved),
            Some(route_target_slot("xai", API_OPENAI_CHAT, "https://api.x.ai/v1").as_str())
        );
        assert!(!prepared.text.contains("test-credential"));
        Ok(())
    }

    #[test]
    fn changing_the_endpoint_does_not_reuse_the_original_credential_or_options() -> TestResult {
        let (_dir, _, store) = store()?;
        let original = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let (_, mut previous) = render_route(&clean_route(&original)?, true)?;
        previous.stream = Some(false);
        previous.models.push("grok-3-mini".to_owned());
        store
            .secrets
            .store(
                &route_slot("xai"),
                Zeroizing::new(b"original-test-credential".to_vec()),
            )
            .map_err(SecretError::diagnostic)?;
        let replacement = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://other.invalid/v1",
            "other-model",
        );
        let (_, imported) = render_route(&clean_route(&original)?, false)?;
        assert!(
            store
                .prepare(&original, b"", &[(original.id.clone(), imported)])
                .is_err()
        );
        assert!(
            store
                .prepare(&original, b"", &[(original.id.clone(), previous.clone())])?
                .key
                .is_some()
        );
        let existing = [(original.id, previous)];
        assert!(store.prepare(&replacement, b"", &existing).is_err());
        let prepared = store.prepare(&replacement, b"new-test-credential", &existing)?;
        assert_eq!(prepared.provider.stream, None);
        assert_eq!(prepared.provider.models, ["other-model"]);
        Ok(())
    }

    #[test]
    fn failed_destination_change_preserves_original_credential_and_removes_staged_key() -> TestResult
    {
        let (_dir, keystore, store) = store()?;
        let old = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let other = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://replacement.invalid/v1",
            "m",
        );
        let (legacy, _) = render_route(&clean_route(&old)?, true)?;
        write_private_atomic(&store.route_path("xai"), legacy.as_bytes())?;
        let original_slot = route_slot("xai");
        store
            .secrets
            .store(&original_slot, Zeroizing::new(b"original-key".to_vec()))
            .map_err(SecretError::diagnostic)?;
        let next = store.prepare(&other, b"replacement-key", &store.read_all()?)?;
        let staged = route_secret_slot("xai", &next.provider)
            .ok_or("missing staged ref")?
            .to_owned();
        assert_ne!(original_slot, staged);

        let marker = store.route_path("xai").with_extension("toml.tmp");
        std::fs::create_dir(&marker)?;
        assert!(store.persist_prepared(next).is_err());
        std::fs::remove_dir(marker)?;
        assert_eq!(
            keystore.stored(&original_slot).as_deref(),
            Some(&b"original-key"[..])
        );
        assert!(keystore.stored(&staged).is_none());
        assert_eq!(store.routes()?[0].base_url, old.base_url);
        assert!(store.routes()?[0].has_secret);

        let next = store.prepare(&other, b"replacement-key", &store.read_all()?)?;
        store.persist_prepared(next)?;
        let reopened = ProviderStore::from_parts(store.home.clone(), keystore.clone());
        assert_eq!(reopened.routes()?[0].base_url, other.base_url);
        assert!(reopened.routes()?[0].has_secret);
        assert_eq!(
            keystore.stored(&staged).as_deref(),
            Some(&b"replacement-key"[..])
        );
        assert!(keystore.stored(&original_slot).is_none());
        assert!(
            reopened
                .prepare(&other, b"", &reopened.read_all()?)?
                .key
                .is_some()
        );
        reopened.delete_route("xai".to_owned())?;
        assert!(keystore.stored(&staged).is_none());
        Ok(())
    }

    #[test]
    fn key_rotation_only_becomes_visible_after_route_commit() -> TestResult {
        let (_dir, keystore, store) = store()?;
        let route = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let save = |bytes: &[u8]| -> TestResult {
            let prepared = store.prepare(&route, bytes, &store.read_all()?)?;
            store.persist_prepared(prepared)?;
            Ok(())
        };
        save(b"original")?;
        let first = route_target_slot("xai", API_OPENAI_CHAT, &route.base_url);
        let second =
            crate::secrets::next_route_slot("xai", API_OPENAI_CHAT, &route.base_url, Some(&first));
        let marker = store.route_path("xai").with_extension("toml.tmp");
        std::fs::create_dir(&marker)?;
        assert!(save(b"failed").is_err());
        std::fs::remove_dir(marker)?;
        assert_eq!(keystore.stored(&first).as_deref(), Some(&b"original"[..]));
        assert!(keystore.stored(&second).is_none());
        save(b"rotated")?;
        let saved = store.load_route("xai")?.ok_or("missing route")?;
        assert_eq!(route_secret_slot("xai", &saved), Some(second.as_str()));
        assert_eq!(keystore.stored(&second).as_deref(), Some(&b"rotated"[..]));
        assert!(keystore.stored(&first).is_none());
        save(b"final")?;
        assert_eq!(keystore.stored(&first).as_deref(), Some(&b"final"[..]));
        assert!(keystore.stored(&second).is_none());
        Ok(())
    }

    #[test]
    fn unavailable_keystore_keeps_the_destination_reference_for_delete_retry() -> TestResult {
        let (_dir, keystore, store) = store()?;
        let route = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let prepared = store.prepare(&route, b"fixture-key", &[])?;
        let slot = route_secret_slot("xai", &prepared.provider)
            .ok_or("missing bound reference")?
            .to_owned();
        store.persist_prepared(prepared)?;
        keystore.fail_next(crate::secrets::KeystoreError::Unavailable);
        assert!(store.delete_route("xai".to_owned()).is_err());
        assert!(store.load_route("xai")?.is_some());
        assert!(keystore.stored(&slot).is_some());

        keystore.clear_failure();
        store.delete_route("xai".to_owned())?;
        assert!(store.load_route("xai")?.is_none());
        assert!(keystore.stored(&slot).is_none());
        Ok(())
    }

    #[test]
    fn restored_destination_bound_reference_cannot_be_reused_at_another_url() -> TestResult {
        let (_dir, _, store) = store()?;
        let route = route(
            "xai",
            ProviderKind::OpenAiCompatible,
            "https://api.x.ai/v1",
            "grok-4.6",
        );
        let prepared = store.prepare(&route, b"new-key", &[])?;
        let mut wrong_destination = prepared.provider.clone();
        wrong_destination.base_url = "https://other.invalid/v1".to_owned();
        assert!(route_secret_slot("xai", &wrong_destination).is_none());

        let backup = prepared.text.clone();
        store.persist_prepared(prepared)?;
        let (_restored_dir, _, restored) = self::store()?;
        write_private_atomic(&restored.route_path("xai"), backup.as_bytes())?;
        assert_eq!(restored.routes()?[0].base_url, route.base_url);
        assert!(!restored.routes()?[0].has_secret);
        Ok(())
    }

    #[test]
    fn invalid_input_is_reported_not_saved() -> TestResult {
        let (_dir, keystore, store) = store()?;
        let bad = route("Bad Id", ProviderKind::OpenAi, "", "");
        let outcome = store.save_route(bad, b"sk".to_vec())?;
        assert_eq!(outcome.outcome, ValidationOutcome::InvalidRoute);
        assert!(!outcome.saved);
        let no_key = route("ok", ProviderKind::OpenAi, "", "");
        let outcome = store.save_route(no_key, Vec::new())?;
        assert_eq!(outcome.outcome, ValidationOutcome::InvalidRoute);
        assert_eq!(
            outcome.detail.as_deref(),
            Some("an API key is required for this provider")
        );
        assert!(keystore.stored("route-ok").is_none());
        assert!(store.routes()?.is_empty());
        Ok(())
    }

    #[test]
    fn foreign_provider_files_are_ignored() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        let dir = store.home().providers_dir();
        std::fs::create_dir_all(&dir)?;
        let body = "api = \"openai-chat\"\nbase_url = \"https://x.test/v1\"\n";
        std::fs::write(
            dir.join("other.toml"),
            format!("name = \"different\"\n{body}"),
        )?;
        std::fs::write(
            dir.join("envkey.toml"),
            format!("name = \"envkey\"\nauth = \"env:SOME_KEY\"\n{body}"),
        )?;
        std::fs::write(dir.join("notes.txt"), "x")?;
        std::fs::write(
            dir.join("mine.toml"),
            format!("name = \"mine\"\nauth = \"secrets:route-mine\"\n{body}"),
        )?;
        let routes = store.routes()?;
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].id, "mine");
        assert!(!routes[0].has_secret);
        Ok(())
    }

    #[test]
    fn unknown_route_errors() -> TestResult {
        let (_dir, _keystore, store) = store()?;
        assert!(matches!(
            store.activate_route("nope".to_owned(), "m".to_owned()),
            Err(MobileError::Session { .. })
        ));
        assert!(matches!(
            store.validate_route("nope".to_owned()),
            Err(MobileError::Session { .. })
        ));
        assert!(matches!(
            store.delete_route("../x".to_owned()),
            Err(MobileError::Session { .. })
        ));
        Ok(())
    }

    #[cfg(not(feature = "app-provider-management"))]
    #[test]
    fn save_without_feature_is_not_checked_and_saved() -> TestResult {
        let (_dir, keystore, store) = store()?;
        let outcome = store.save_route(
            route("main", ProviderKind::OpenAi, "", "gpt-x"),
            b"sk-test".to_vec(),
        )?;
        assert_eq!(outcome.outcome, ValidationOutcome::NotChecked);
        assert!(outcome.saved);
        assert_eq!(
            keystore
                .stored(&route_target_slot(
                    "main",
                    API_OPENAI_RESPONSES,
                    "https://api.openai.com/v1"
                ))
                .as_deref(),
            Some(&b"sk-test"[..])
        );
        let routes = store.routes()?;
        assert_eq!(routes.len(), 1);
        assert!(routes[0].has_secret);
        assert_eq!(routes[0].default_model, "gpt-x");
        Ok(())
    }

    #[cfg(not(feature = "app-provider-management"))]
    #[test]
    fn delete_removes_file_slot_and_active() -> TestResult {
        let (_dir, keystore, store) = store()?;
        store.save_route(
            route("main", ProviderKind::OpenAi, "", "gpt-x"),
            b"sk-test".to_vec(),
        )?;
        store.set_route_models(
            "main".to_owned(),
            vec!["gpt-x".to_owned(), "vision-x".to_owned()],
        )?;
        store.activate_route("main".to_owned(), "gpt-y".to_owned())?;
        assert_eq!(
            store.route_models("main".to_owned())?,
            ["gpt-y", "gpt-x", "vision-x"]
        );
        store.save_route(route("main", ProviderKind::OpenAi, "", "gpt-x"), Vec::new())?;
        assert_eq!(
            store.route_models("main".to_owned())?,
            ["gpt-x", "gpt-y", "vision-x"]
        );
        assert!(
            store
                .routes()?
                .iter()
                .any(|r| r.active && r.default_model == "gpt-x")
        );
        store.delete_route("main".to_owned())?;
        assert!(store.routes()?.is_empty());
        assert!(
            keystore
                .stored(&route_target_slot(
                    "main",
                    API_OPENAI_RESPONSES,
                    "https://api.openai.com/v1"
                ))
                .is_none()
        );
        assert!(store.home().active_route()?.is_none());
        Ok(())
    }

    #[cfg(feature = "app-provider-management")]
    mod network {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        /// Serves canned answers; each request text goes to the channel.
        fn serve(
            status: u16,
            body: &'static str,
        ) -> Result<(u16, mpsc::Receiver<String>), std::io::Error> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                    if tx
                        .send(String::from_utf8_lossy(&request).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            });
            Ok((port, rx))
        }

        fn local_route(port: u16, model: &str) -> ProviderRoute {
            route(
                "local",
                ProviderKind::OpenAiCompatible,
                &format!("http://127.0.0.1:{port}/v1"),
                model,
            )
        }

        #[test]
        fn valid_discovery_saves_and_activates() -> TestResult {
            let (port, rx) = serve(
                200,
                r#"{"object":"list","data":[{"id":"m1"},{"id":"m2"},{"id":"m1"}]}"#,
            )?;
            let (_dir, keystore, store) = store()?;
            let outcome = store.save_route(local_route(port, "m1"), b"sk-test".to_vec())?;
            assert_eq!(outcome.outcome, ValidationOutcome::Valid);
            assert_eq!(outcome.model_count, 2);
            assert_eq!(outcome.models, vec!["m1".to_owned(), "m2".to_owned()]);
            assert!(outcome.saved);
            let request = rx
                .recv_timeout(Duration::from_secs(5))?
                .to_ascii_lowercase();
            assert!(request.contains("authorization: bearer sk-test"));
            assert_eq!(
                keystore
                    .stored(&route_target_slot(
                        "local",
                        API_OPENAI_CHAT,
                        &local_route(port, "m1").base_url,
                    ))
                    .as_deref(),
                Some(&b"sk-test"[..])
            );
            assert_eq!(store.routes()?.len(), 1);
            assert_eq!(store.route_models("local".into())?,["m1","m2"]);
            store.set_route_models("local".into(),vec!["m1".into()])?;
            let refreshed=store.refresh_route_catalog("local".into())?;
            assert!(refreshed.saved);
            assert_eq!(store.route_models("local".into())?,["m1","m2"]);
            store.activate_route("local".to_owned(), "m1".to_owned())?;
            #[cfg(feature="local-host")]
            let _model = build_model_provider(store.home(), store.resolver())?;
            Ok(())
        }

        #[test]
        fn shared_discovery_keeps_two_provider_catalogues_and_role_choices() -> TestResult {
            let (port_a, _requests_a)=serve(200,r#"{"data":[{"id":"shared"},{"id":"only-a"}]}"#)?;
            let (port_b, _requests_b)=serve(200,r#"{"data":[{"id":"shared"},{"id":"only-b"}]}"#)?;
            let (dir,keystore,store)=store()?;
            for (id,port) in [("first",port_a),("second",port_b)] {
                let route=route(id,ProviderKind::OpenAiCompatible,&format!("http://127.0.0.1:{port}/v1"),"shared");
                assert!(store.save_route(route,Vec::new())?.saved);
            }
            store.set_app_model_assignment(AppFunction::Chat,AppModelChoice::Exact {
                provider:"first".into(),model:"shared".into(),
            })?;
            store.set_app_model_assignment(AppFunction::Translation,AppModelChoice::Exact {
                provider:"second".into(),model:"shared".into(),
            })?;
            let reopened=ProviderStore::new(dir.path().to_str().ok_or("profile path")?.to_owned(),keystore)?;
            assert_eq!(reopened.route_models("first".into())?,["shared","only-a"]);
            assert_eq!(reopened.route_models("second".into())?,["shared","only-b"]);
            reopened.set_route_models("first".into(),vec!["shared".into()])?;
            assert!(reopened.refresh_route_catalog("first".into())?.saved);
            assert_eq!(reopened.route_models("first".into())?,["shared","only-a"]);
            assert_eq!(reopened.route_models("second".into())?,["shared","only-b"]);
            reopened.delete_route("first".into())?;
            assert!(reopened.app_model_assignment(AppFunction::Chat)?.unavailable);
            assert_eq!(reopened.app_model_assignment(AppFunction::Translation)?.provider.as_deref(),Some("second"));
            Ok(())
        }

        #[test]
        fn rejected_key_persists_nothing() -> TestResult {
            let (port, _rx) = serve(401, r#"{"error":"no"}"#)?;
            let (_dir, keystore, store) = store()?;
            let outcome = store.save_route(local_route(port, ""), b"sk-bad".to_vec())?;
            assert_eq!(outcome.outcome, ValidationOutcome::Rejected);
            assert_eq!(outcome.http_status, Some(401));
            assert!(!outcome.saved);
            assert!(store.routes()?.is_empty());
            assert!(
                keystore
                    .stored(&route_target_slot(
                        "local",
                        API_OPENAI_CHAT,
                        &local_route(port, "").base_url,
                    ))
                    .is_none()
            );
            Ok(())
        }

        #[test]
        fn missing_listing_is_unsupported_but_saved() -> TestResult {
            let (port, _rx) = serve(404, "{}")?;
            let (_dir, _keystore, store) = store()?;
            let outcome = store.save_route(local_route(port, "m1"), b"sk-test".to_vec())?;
            assert_eq!(outcome.outcome, ValidationOutcome::DiscoveryUnsupported);
            assert!(outcome.saved);
            assert_eq!(store.routes()?.len(), 1);
            Ok(())
        }

        #[test]
        fn delete_removes_file_slot_and_active() -> TestResult {
            let (port, _rx) = serve(404, "{}")?;
            let (_dir, keystore, store) = store()?;
            store.save_route(local_route(port, "m1"), b"sk-test".to_vec())?;
            store.activate_route("local".to_owned(), "m1".to_owned())?;
            store.delete_route("local".to_owned())?;
            assert!(store.routes()?.is_empty());
            assert!(
                keystore
                    .stored(&route_target_slot(
                        "local",
                        API_OPENAI_CHAT,
                        &local_route(port, "m1").base_url,
                    ))
                    .is_none()
            );
            assert!(store.home().active_route()?.is_none());
            Ok(())
        }
    }
}
