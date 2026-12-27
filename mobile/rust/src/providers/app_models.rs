//! Shared native ABI for application model settings. Every app can use the
//! same Harwness provider store; no application-specific registry or key store.
use super::{ProviderStore, internal, route_config};
use crate::types::MobileError;
use harw_config::app_models::{self, AppModelBindings, AppModelRole, AppModelSelection, profile};
use std::sync::PoisonError;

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
}

impl From<AppModelChoice> for AppModelSelection {
    fn from(value: AppModelChoice) -> Self {
        match value {
            AppModelChoice::Disabled => Self::Disabled,
            AppModelChoice::HostDefault => Self::HostDefault,
            AppModelChoice::Uia => Self::Uia,
            AppModelChoice::Exact { provider, model } => Self::Exact { provider, model },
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
