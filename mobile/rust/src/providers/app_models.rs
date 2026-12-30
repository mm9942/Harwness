//! Shared native ABI for application model settings. Every app can use the
//! same Harwness provider store; no application-specific registry or key store.
use super::{ProviderStore, internal, route_config};
use crate::types::MobileError;
use harw_config::app_models::{self, AppModelBindings, AppModelRole, AppModelSelection, profile};
use std::{collections::BTreeMap,path::{Path,PathBuf},sync::{LazyLock,Mutex,PoisonError}};

// Cooperating local writes retire same-profile, same-role permits even when
// switching away and back. Independent role/profile assignments do not collide.
static ASSIGNMENT_EPOCHS:LazyLock<Mutex<BTreeMap<(PathBuf,AppModelRole),u64>>>=LazyLock::new(||Mutex::new(BTreeMap::new()));
pub(super) fn assignment_epoch(profile:&Path,role:AppModelRole)->u64 {
    *ASSIGNMENT_EPOCHS.lock().unwrap_or_else(PoisonError::into_inner).get(&(profile.to_path_buf(),role)).unwrap_or(&0)
}
fn advance_assignment(profile:&Path,role:AppModelRole) {
    let mut epochs=ASSIGNMENT_EPOCHS.lock().unwrap_or_else(PoisonError::into_inner);
    let epoch=epochs.entry((profile.to_path_buf(),role)).or_default();*epoch=epoch.wrapping_add(1);
}

/// Shared typed external reference pin; never grants native network authority.
#[cfg(feature="app-provider-management")]
pub(super) struct ExternalRolePin{
    home:crate::home::AppHome,role:AppModelRole,selection:AppModelSelection,epoch:u64,
}
#[cfg(feature="app-provider-management")]
impl ExternalRolePin{
    /// Called under the common provider write lock.
    pub(super) fn capture(home:&crate::home::AppHome,role:AppModelRole,selection:AppModelSelection)->Result<Self,MobileError>{
        let fail=super::local_translation::unavailable;
        let active=harw_home::active_profile_name(home.home());
        if !selection.valid_external_reference()||
            harw_home::profile_dir(home.home(),&active).map_err(|_|fail())?!=home.profile_dir()||
            profile::load(home.profile_dir()).map_err(|_|fail())?.selection(role)!=selection{return Err(fail());}
        Ok(Self{home:home.clone(),role,selection,epoch:assignment_epoch(home.profile_dir(),role)})
    }
    pub(super) fn current(&self)->bool{
        let Ok(_lock)=super::ROUTE_WRITES.lock() else{return false;};
        self.current_locked()
    }
    /// Caller holds ROUTE_WRITES across the entire role set.
    pub(super) fn current_locked(&self)->bool{
        let active=harw_home::active_profile_name(self.home.home());
        harw_home::profile_dir(self.home.home(),&active).is_ok_and(|p|p==self.home.profile_dir())&&
            assignment_epoch(self.home.profile_dir(),self.role)==self.epoch&&
            profile::load(self.home.profile_dir()).is_ok_and(|s|s.selection(self.role)==self.selection)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppFunction {
    Chat,
    Translation,
    Terminology,
    Continuity,
    Verification,
}

impl From<AppFunction> for AppModelRole {
    fn from(value: AppFunction) -> Self {
        match value {
            AppFunction::Chat => Self::Chat,
            AppFunction::Translation => Self::Translation,
            AppFunction::Terminology => Self::Terminology,
            AppFunction::Continuity => Self::Continuity,
            AppFunction::Verification => Self::Verification,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppModelChoice {
    Disabled,
    HostDefault,
    Uia,
    Exact { provider: String, model: String },
    External { provider:String, account:String, model:String },
}

impl From<AppModelChoice> for AppModelSelection {
    fn from(value: AppModelChoice) -> Self {
        match value {
            AppModelChoice::Disabled => Self::Disabled,
            AppModelChoice::HostDefault => Self::HostDefault,
            AppModelChoice::Uia => Self::Uia,
            AppModelChoice::Exact { provider, model } => Self::Exact { provider, model },
            AppModelChoice::External {provider,account,model}=>Self::External{provider,account,model},
        }
    }
}

impl From<AppModelSelection> for AppModelChoice {
    fn from(value: AppModelSelection) -> Self {
        match value {
            AppModelSelection::Disabled => Self::Disabled,
            AppModelSelection::HostDefault => Self::HostDefault,
            AppModelSelection::Uia => Self::Uia,
            AppModelSelection::Exact { provider, model } => Self::Exact { provider, model },
            AppModelSelection::External {provider,account,model}=>Self::External{provider,account,model},
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AppModelProvider {
    pub provider: String,
    pub enabled: bool,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AppModelAssignment {
    pub selection: AppModelChoice,
    /// Exact resolved configuration, not proof of network or authentication.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub unavailable: bool,
}

impl ProviderStore {
    fn app_assignment(
        bindings: &AppModelBindings, config: &harw_config::ResolvedConfig, role: AppModelRole,
    ) -> AppModelAssignment {
        let selection = bindings.selection(role).into();
        match bindings.resolve(config, role) {
            Ok(Some(model)) => AppModelAssignment {
                selection, provider: Some(model.provider), model: Some(model.id), unavailable: false,
            },
            Ok(None) => AppModelAssignment {
                selection, provider: None, model: None, unavailable: false,
            },
            Err(_) => AppModelAssignment {
                selection, provider: None, model: None, unavailable: true,
            },
        }
    }
}

#[uniffi::export]
impl ProviderStore {
    /// Local profile only; a connected host must expose its own authenticated
    /// configuration view. Never interpret local entries as remote grants.
    pub fn app_model_catalog(&self) -> Result<Vec<AppModelProvider>, MobileError> {
        let _guard = super::ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let config = route_config(&self.home)?;
        Ok(app_models::catalog(&config).into_iter().map(|entry| AppModelProvider {
            provider: entry.provider, enabled: entry.enabled, models: entry.models,
        }).collect())
    }

    pub fn app_model_assignment(&self, role: AppFunction) -> Result<AppModelAssignment, MobileError> {
        let _guard = super::ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let config = route_config(&self.home)?;
        let saved = profile::load(self.home.profile_dir())
            .map_err(|_| internal("Could not read the app model assignments"))?;
        Ok(Self::app_assignment(&saved, &config, role.into()))
    }

    /// Persists an exact role selection using the same profile store and
    /// live provider catalogue. Does not change the active chat model.
    pub fn set_app_model_assignment(
        &self, role: AppFunction, choice: AppModelChoice,
    ) -> Result<AppModelAssignment, MobileError> {
        let _guard = super::ROUTE_WRITES.lock().unwrap_or_else(PoisonError::into_inner);
        let config = route_config(&self.home)?;
        let role = role.into();
        let outcome = profile::set(self.home.profile_dir(), &config, role, choice.into())
            .map_err(|_| internal("Could not save the selected app model"))?;
        advance_assignment(self.home.profile_dir(),role);
        // A post-commit durability warning is not an uncommitted write.
        // Do not falsely claim success; caller can read the stored state.
        if !matches!(outcome, harw_config::writer::ConfigSaveOutcome::Committed) {
            return Err(internal("App model assignment committed; durability uncertain, reload settings"));
        }
        let saved = profile::load(self.home.profile_dir())
            .map_err(|_| internal("Could not reload the app model assignments"))?;
        Ok(Self::app_assignment(&saved, &config, role))
    }
}
