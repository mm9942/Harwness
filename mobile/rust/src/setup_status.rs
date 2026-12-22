//! Setup status of the phone: local checks only, no network and no model call.
//! The result never holds a key, a path or a URL.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use harw_config::ProviderToml;

use crate::home::{AppHome, LOCAL_ROUTE_ID};
use crate::providers::{ProviderStore, validated_chat_route};
use crate::secrets::{PlatformKeystore, route_secret_slot};
use crate::types::{MobileError, ProviderKind};
use crate::uia::{LocalAssistantSetup, UiaStore};

/// Used by the storage check only. Route slots start with `route-`.
const PROBE_SLOT: &str = "setup-check";
const PROBE_BYTES: &[u8] = b"harw setup check";

// Two windows must not delete each other's probe.
static PROBE: Mutex<()> = Mutex::new(());

/// What was checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceSetupCheck {
    KeyStorage,
    Assistant,
    Model,
}

/// Result of a check. `Unknown` means that nothing could be established.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceSetupState {
    Ready,
    ActionNeeded,
    /// Not required. Used by the app for its own cards.
    Optional,
    Unknown,
}

/// Why a check has its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileDeviceSetupReason {
    StorageUsable,
    StorageFailed,
    AssistantChosen,
    AssistantNotChosen,
    AssistantUnavailable,
    ModelOnDevice,
    /// The key exists. Whether the provider accepts it was not tested.
    ProviderKeyStored,
    ProviderWithoutKey,
    ModelNotChosen,
    ModelFileMissing,
    EngineMissing,
    RouteMissing,
    KeyMissing,
    /// The UIA names its own model, and that one is no longer available.
    AssistantModelMissing,
    Unreadable,
}

/// One checked part of the setup.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceSetupCard {
    pub id: MobileDeviceSetupCheck,
    pub state: MobileDeviceSetupState,
    pub reason: MobileDeviceSetupReason,
    pub observed_at_ms: i64,
}

/// The required checks of this device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDeviceSetup {
    pub cards: Vec<MobileDeviceSetupCard>,
    /// Saved route id that the provider test can check when the user asks for it.
    pub test_route: Option<String>,
}

type Finding = (MobileDeviceSetupState, MobileDeviceSetupReason);

const UNREADABLE: Finding = (
    MobileDeviceSetupState::Unknown,
    MobileDeviceSetupReason::Unreadable,
);

const fn ready(reason: MobileDeviceSetupReason) -> Finding {
    (MobileDeviceSetupState::Ready, reason)
}

const fn missing(reason: MobileDeviceSetupReason) -> Finding {
    (MobileDeviceSetupState::ActionNeeded, reason)
}

/// Checks key storage, the chosen UIA and the model of a new local chat.
#[uniffi::export]
pub fn device_setup_status(
    files_dir: String,
    keystore: Arc<dyn PlatformKeystore>,
) -> Result<MobileDeviceSetup, MobileError> {
    let home = AppHome::open(Path::new(&files_dir))?;
    let observed_at_ms = jiff::Timestamp::now().as_millisecond();
    let assistant = UiaStore::new(files_dir).and_then(|store| store.local_assistant());
    let (model, test_route) = match &assistant {
        Ok(setup) => model_finding(&home, &keystore, setup),
        Err(_) => (UNREADABLE, None),
    };
    let findings = [
        (
            MobileDeviceSetupCheck::KeyStorage,
            storage_finding(keystore.as_ref()),
        ),
        (
            MobileDeviceSetupCheck::Assistant,
            assistant.as_ref().map_or(UNREADABLE, assistant_finding),
        ),
        (MobileDeviceSetupCheck::Model, model),
    ];
    Ok(MobileDeviceSetup {
        cards: findings
            .into_iter()
            .map(|(id, (state, reason))| MobileDeviceSetupCard {
                id,
                state,
                reason,
                observed_at_ms,
            })
            .collect(),
        test_route,
    })
}

/// A real round trip with fixed, non-secret bytes.
fn storage_finding(keystore: &dyn PlatformKeystore) -> Finding {
    let _guard = PROBE.lock().unwrap_or_else(PoisonError::into_inner);
    let slot = || PROBE_SLOT.to_owned();
    let kept = keystore.wrap(slot(), PROBE_BYTES.to_vec()).is_ok()
        && keystore
            .unwrap(slot())
            .is_ok_and(|bytes| bytes == PROBE_BYTES);
    // Also after a failure: a partly written probe must not stay behind.
    let removed = keystore.delete(slot()).is_ok();
    if kept && removed {
        ready(MobileDeviceSetupReason::StorageUsable)
    } else {
        missing(MobileDeviceSetupReason::StorageFailed)
    }
}

fn assistant_finding(setup: &LocalAssistantSetup) -> Finding {
    if setup.available {
        ready(MobileDeviceSetupReason::AssistantChosen)
    } else if setup
        .uia_id
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
    {
        missing(MobileDeviceSetupReason::AssistantNotChosen)
    } else {
        missing(MobileDeviceSetupReason::AssistantUnavailable)
    }
}

/// The model a new local chat would really use, and the route that can be tested.
fn model_finding(
    home: &AppHome,
    keystore: &Arc<dyn PlatformKeystore>,
    assistant: &LocalAssistantSetup,
) -> (Finding, Option<String>) {
    let own = assistant.model.is_some();
    let selection = match &assistant.model {
        Some(model) => model.clone(),
        None => match home.active_route() {
            Ok(Some((route, model))) if !model.is_empty() => format!("{route}/{model}"),
            Ok(_) => return (missing(MobileDeviceSetupReason::ModelNotChosen), None),
            Err(_) => return (UNREADABLE, None),
        },
    };
    let Ok((route, _)) = validated_chat_route(home, &selection) else {
        let route = selection.split_once('/').map_or("", |(route, _)| route);
        let finding = if own {
            missing(MobileDeviceSetupReason::AssistantModelMissing)
        } else if route == LOCAL_ROUTE_ID {
            missing(MobileDeviceSetupReason::ModelFileMissing)
        } else if route == crate::codex_local::ROUTE_ID
            && home.providers_dir().join("codex.toml").is_file()
        {
            // The catalog of saved routes rejects the `file-json:` login of this
            // route, but the runtime uses it as the active one.
            key_finding(keystore.as_ref(), crate::codex_local::CREDENTIAL_SLOT)
        } else {
            missing(MobileDeviceSetupReason::RouteMissing)
        };
        return (finding, None);
    };
    if route == LOCAL_ROUTE_ID {
        let finding = if engine_available() {
            ready(MobileDeviceSetupReason::ModelOnDevice)
        } else {
            missing(MobileDeviceSetupReason::EngineMissing)
        };
        return (finding, None);
    }
    let finding = route_finding(home, keystore, &route);
    // These two sign in with an account instead of a stored API key.
    let testable = finding.0 == MobileDeviceSetupState::Ready
        && route != crate::codex_local::ROUTE_ID
        && route != crate::chatgpt_local::ROUTE_ID;
    (finding, testable.then_some(route))
}

/// The credential of a route file that was just validated.
fn route_finding(home: &AppHome, keystore: &Arc<dyn PlatformKeystore>, route: &str) -> Finding {
    let path = home.providers_dir().join(format!("{route}.toml"));
    let Some(provider) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<ProviderToml>(&text).ok())
    else {
        return UNREADABLE;
    };
    let slot = if route == crate::chatgpt_local::ROUTE_ID && provider.auth.is_none() {
        Some(crate::chatgpt_local::CREDENTIAL_SLOT)
    } else {
        route_secret_slot(route, &provider)
    };
    if let Some(slot) = slot {
        return key_finding(keystore.as_ref(), slot);
    }
    let Ok(routes) = ProviderStore::from_parts(home.clone(), keystore.clone()).routes() else {
        return UNREADABLE;
    };
    match routes.iter().find(|saved| saved.id == route) {
        Some(saved) if saved.kind == ProviderKind::OpenAiCompatible => {
            ready(MobileDeviceSetupReason::ProviderWithoutKey)
        }
        Some(_) => missing(MobileDeviceSetupReason::KeyMissing),
        None => UNREADABLE,
    }
}

/// Asks the keystore directly: `KeystoreSecretResolver::has` reports an error as missing.
fn key_finding(keystore: &dyn PlatformKeystore, slot: &str) -> Finding {
    match keystore.contains(slot.to_owned()) {
        Ok(true) => ready(MobileDeviceSetupReason::ProviderKeyStored),
        Ok(false) => missing(MobileDeviceSetupReason::KeyMissing),
        Err(_) => UNREADABLE,
    }
}

#[cfg(feature = "local-host")]
fn engine_available() -> bool {
    harw_llama::engine_available()
}

#[cfg(not(feature = "local-host"))]
fn engine_available() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::KeystoreError;
    use crate::secrets::test_support::MemoryKeystore;
    use crate::types::ProviderRoute;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn files(dir: &tempfile::TempDir) -> Result<String, &'static str> {
        Ok(dir.path().to_str().ok_or("non-utf8 temp path")?.to_owned())
    }

    fn finding(setup: &MobileDeviceSetup, id: MobileDeviceSetupCheck) -> Option<Finding> {
        setup
            .cards
            .iter()
            .find(|card| card.id == id)
            .map(|card| (card.state, card.reason))
    }

    #[test]
    fn a_fresh_home_needs_only_a_model_and_leaves_no_probe() -> TestResult {
        let dir = tempfile::tempdir()?;
        let keystore = MemoryKeystore::new();
        let setup = device_setup_status(files(&dir)?, keystore.clone())?;
        assert_eq!(
            setup.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
            [
                MobileDeviceSetupCheck::KeyStorage,
                MobileDeviceSetupCheck::Assistant,
                MobileDeviceSetupCheck::Model,
            ]
        );
        assert_eq!(
            finding(&setup, MobileDeviceSetupCheck::KeyStorage),
            Some(ready(MobileDeviceSetupReason::StorageUsable))
        );
        assert_eq!(
            finding(&setup, MobileDeviceSetupCheck::Assistant),
            Some(ready(MobileDeviceSetupReason::AssistantChosen))
        );
        assert_eq!(
            finding(&setup, MobileDeviceSetupCheck::Model),
            Some(missing(MobileDeviceSetupReason::ModelNotChosen))
        );
        assert_eq!(setup.test_route, None);
        assert_eq!(keystore.stored(PROBE_SLOT), None);
        Ok(())
    }

    #[test]
    fn a_failing_keystore_is_reported() -> TestResult {
        let dir = tempfile::tempdir()?;
        let keystore = MemoryKeystore::new();
        keystore.fail_next(KeystoreError::Unavailable);
        let setup = device_setup_status(files(&dir)?, keystore)?;
        assert_eq!(
            finding(&setup, MobileDeviceSetupCheck::KeyStorage),
            Some(missing(MobileDeviceSetupReason::StorageFailed))
        );
        Ok(())
    }

    #[test]
    fn an_active_route_without_its_key_needs_action_and_leaks_nothing() -> TestResult {
        let dir = tempfile::tempdir()?;
        let files = files(&dir)?;
        let keystore = MemoryKeystore::new();
        let store = ProviderStore::new(files.clone(), keystore.clone())?;
        store.import_route(
            ProviderRoute {
                id: "mine".to_owned(),
                kind: ProviderKind::OpenAi,
                base_url: "https://setup-check.example/v1".to_owned(),
                default_model: "model-a".to_owned(),
                has_secret: false,
                active: false,
            },
            Vec::new(),
        )?;
        store.activate_route("mine".to_owned(), "model-a".to_owned())?;
        let setup = device_setup_status(files.clone(), keystore)?;
        assert_eq!(
            finding(&setup, MobileDeviceSetupCheck::Model),
            Some(missing(MobileDeviceSetupReason::KeyMissing))
        );
        assert_eq!(setup.test_route, None);
        let shown = format!("{setup:?}");
        assert!(!shown.contains(&files));
        assert!(!shown.contains("setup-check.example"));
        Ok(())
    }

    #[test]
    fn an_unreadable_codex_key_is_not_a_missing_one() -> TestResult {
        let dir = tempfile::tempdir()?;
        let files = files(&dir)?;
        let home = AppHome::open(Path::new(&files))?;
        std::fs::write(
            home.providers_dir().join("codex.toml"),
            "name = \"codex\"\napi = \"openai-responses\"\nbase_url = \"https://codex.example\"\n\
             auth = \"file-json:/codex/auth.json#/tokens/access_token\"\nmodels = []\n",
        )?;
        home.set_active_route(crate::codex_local::ROUTE_ID, "model-a")?;
        let keystore = MemoryKeystore::new();
        let model = |keystore: &Arc<MemoryKeystore>| {
            device_setup_status(files.clone(), keystore.clone()).map(|setup| {
                (
                    finding(&setup, MobileDeviceSetupCheck::Model),
                    setup.test_route,
                )
            })
        };
        assert_eq!(
            model(&keystore)?,
            (Some(missing(MobileDeviceSetupReason::KeyMissing)), None)
        );
        keystore.wrap(
            crate::codex_local::CREDENTIAL_SLOT.to_owned(),
            b"test".to_vec(),
        )?;
        assert_eq!(
            model(&keystore)?,
            (
                Some(ready(MobileDeviceSetupReason::ProviderKeyStored)),
                None
            )
        );
        keystore.fail_next(KeystoreError::Unavailable);
        assert_eq!(model(&keystore)?, (Some(UNREADABLE), None));
        Ok(())
    }
}
