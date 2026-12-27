//! Shared model choice vocabulary for Harwness application adapters.
//! The existing provider and model stores are authoritative; this module
//! persists references only. It never authenticates, discovers, or invokes.
pub mod profile;

use std::collections::{BTreeMap, BTreeSet};
use serde::{Deserialize, Serialize};
use crate::{ModelRef, ResolvedConfig};

/// Functional selections, independent of the global conversation model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppModelRole {
    Chat,
    Translation,
    Terminology,
    Continuity,
    Verification,
}

/// Explicit choice. Inheritance is never implied by an invalid exact choice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppModelSelection {
    #[default]
    Disabled,
    HostDefault,
    Uia,
    Exact { provider: String, model: String },
    /// A locally verified app-owned account reference, not a native API route.
    /// The account owner must independently resolve grants and model catalogue.
    External { provider:String, account:String, model:String },
}

impl AppModelSelection {
    /// Syntax only. Only opaque 256-bit lowercase hex local account references
    /// can be stored; no access/refresh tokens, URLs or account identities.
    pub fn valid_external_reference(&self)->bool {
        let Self::External{provider,account,model}=self else{return false};
        !provider.is_empty()&&provider.len()<=64&&provider.bytes().all(|c|c.is_ascii_lowercase()||c.is_ascii_digit()||matches!(c,b'-'|b'_'|b'.'))&&
            account.len()==64&&account.bytes().all(|c|c.is_ascii_digit()||matches!(c,b'a'..=b'f'))&&
            !model.is_empty()&&model.len()<=128&& !model.get(..3).is_some_and(|p|p.eq_ignore_ascii_case("sk-"))&&model.bytes().all(|c|c.is_ascii_alphanumeric()||matches!(c,b'-'|b'_'|b'.'|b':'|b'/'))
    }
}

/// Per-profile references. No credentials, endpoints, or model content.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppModelBindings {
    #[serde(default)]
    roles: BTreeMap<AppModelRole, AppModelSelection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionError {
    MissingDefault,
    UnavailableProvider,
    UnknownModel,
    ExternalOwnerRequired,
}

/// Safe catalogue projection for an already authorized app configuration
/// view. 'enabled' is configuration, not proof of credentials or inference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppProviderModels {
    pub provider: String,
    pub enabled: bool,
    pub models: Vec<String>,
}

fn models(config: &ResolvedConfig, provider: &str) -> BTreeSet<String> {
    config.providers.get(provider).into_iter().flat_map(|p| p.models.iter().cloned())
        .chain(config.models_of(provider).into_iter().map(|m| m.id.clone()))
        .filter(|model| !model.trim().is_empty())
        .collect()
}

#[must_use]
pub fn catalog(config: &ResolvedConfig) -> Vec<AppProviderModels> {
    let mut output: Vec<_> = config.providers.iter().map(|(provider, route)| {
        let models = models(config, provider).into_iter().filter(|id| {
            config.model_prefs.provider(provider)
                .is_none_or(|rule| crate::is_visible(rule, id, false, false))
        }).collect();
        AppProviderModels { provider: provider.clone(), enabled: route.enabled, models }
    }).collect();
    output.sort_by(|a, b| a.provider.cmp(&b.provider));
    output
}

impl AppModelBindings {
    pub(super) fn valid_external_references(&self)->bool {
        self.roles.values().all(|selection|!matches!(selection,AppModelSelection::External{..})||selection.valid_external_reference())
    }
    #[must_use]
    pub fn selection(&self, role: AppModelRole) -> AppModelSelection {
        self.roles.get(&role).cloned().unwrap_or_default()
    }

    pub fn set(&mut self, role: AppModelRole, selection: AppModelSelection) {
        self.roles.insert(role, selection);
    }

    /// Check the current configuration at use time. No fallback on removal,
    /// disablement, missing model, or incomplete UIA pin.
    pub fn resolve(
        &self, config: &ResolvedConfig, role: AppModelRole,
    ) -> Result<Option<ModelRef>, SelectionError> {
        let exact = match self.selection(role) {
            AppModelSelection::Disabled => return Ok(None),
            AppModelSelection::Exact { provider, model } => ModelRef::new(provider, model),
            AppModelSelection::External { .. } => return Err(SelectionError::ExternalOwnerRequired),
            AppModelSelection::HostDefault => default_ref(config)?,
            AppModelSelection::Uia => match (&config.harness.uia_provider, &config.harness.uia_model) {
                (Some(provider), Some(model)) => ModelRef::new(provider, model),
                (None, None) => default_ref(config)?,
                _ => return Err(SelectionError::MissingDefault),
            },
        };
        if !config.providers.get(&exact.provider).is_some_and(|p| p.enabled) {
            return Err(SelectionError::UnavailableProvider);
        }
        if !models(config, &exact.provider).contains(&exact.id) {
            return Err(SelectionError::UnknownModel);
        }
        Ok(Some(exact))
    }
}

fn default_ref(config: &ResolvedConfig) -> Result<ModelRef, SelectionError> {
    match (&config.harness.default_provider, &config.harness.default_model) {
        (Some(provider), Some(model)) => Ok(ModelRef::new(provider, model)),
        _ => Err(SelectionError::MissingDefault),
    }
}

#[cfg(test)]
mod tests;
