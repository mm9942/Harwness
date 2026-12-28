//! Embedded, process-local adapter. Registration limits this handle only.
//! It authenticates neither an Android package nor a remote device.
use super::analysis::{self, AnalysisInput, AnalysisPartition, AnalysisPermit, ExternalAnalysisRoute};
use super::app_models::ExternalRolePin;
use super::local_translation::{Pin, unavailable};
use super::local_document::{ExternalDocumentReview, HINT_BYTES, LocalDocumentReview};
use super::content::{ContentFrame, ContentPermit, ContentSource};
use super::{
    ExternalChatPermit, ExternalDocumentPermit, LocalChatPermit, LocalDocumentPermit,
    AppFunction, LocalPageFrame, ProviderStore, ROUTE_WRITES, ensure_outside_runtime,
};
use crate::{secrets::KeystoreSecretResolver, types::MobileError};
use harw_config::app_models::{AppModelSelection, profile};
use std::sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}};

pub mod series;

const VERSION: u16 = 1;
const MAX_PENDING: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AdapterCapability {
    TranslateContent,
    TranslateDocument,
    Chat,
    ExternalChat,
    ExternalDocument,
    ReviewedSelection,
    AnalyzeContent,
    ExternalAnalysis,
}

#[derive(uniffi::Record)]
pub struct AdapterManifest {
    pub contract_version: u16,
    pub app_id: String,
    pub requested: Vec<AdapterCapability>,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SelectionError {
    #[error("selection unavailable or withdrawn")]
    Unavailable,
}

impl From<uniffi::UnexpectedUniFFICallbackError> for SelectionError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unavailable
    }
}

/// A host supplies a single reviewed foreground selection. No ambient read,
/// path, script, URL, credential or command interface is exposed.
#[uniffi::export(with_foreign)]
pub trait ReviewedSelection: Send + Sync {
    fn take_selection(&self) -> Result<ContentFrame, SelectionError>;
}

fn denied() -> MobileError {
    MobileError::Denied {
        detail: "App adapter capability unavailable".into(),
    }
}

fn negotiate(
    manifest: &AdapterManifest,
    approved: Vec<AdapterCapability>,
) -> Result<Vec<AdapterCapability>, MobileError> {
    let name = &manifest.app_id;
    if manifest.contract_version != VERSION
        || name.is_empty()
        || name.len() > 128
        || !name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
        || manifest.requested.len() > 8
        || approved.len() > 8
        || manifest
            .requested
            .iter()
            .enumerate()
            .any(|(i, c)| manifest.requested[..i].contains(c))
        || approved
            .iter()
            .enumerate()
            .any(|(i, c)| !manifest.requested.contains(c) || approved[..i].contains(c))
    {
        return Err(denied());
    }
    Ok(approved)
}

trait Stop: Send + Sync {
    fn stop(&self);
}
macro_rules! stoppable {
    ($($t:ty),+) => {$(
        impl Stop for $t {
            fn stop(&self) { self.cancel(); }
        }
    )+};
}
stoppable!(
    RoleFence,
    AnalysisPermit,
    ContentPermit,
    LocalChatPermit,
    LocalDocumentPermit,
    ExternalChatPermit,
    ExternalDocumentPermit
);

/// Invalidation only. This handle cannot issue a request or grant access.
#[derive(uniffi::Object)]
pub struct RoleFence {
    local: Vec<Pin>,
    external: Vec<ExternalRolePin>,
    secrets: KeystoreSecretResolver,
    cancelled: AtomicBool,
}

#[uniffi::export]
impl RoleFence {
    /// Check a single coherent view, including assignments for later stages.
    /// Fail closed permanently on any error or change.
    pub fn is_current(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) { return false; }
        let valid = ROUTE_WRITES.lock().is_ok_and(|_guard| {
            self.external.iter().all(ExternalRolePin::current_locked)
                && self.local.iter().all(|pin| pin.current_locked(&self.secrets))
        });
        if !valid { self.cancel(); }
        !self.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Active {
    operations: Vec<Weak<dyn Stop>>,
    selection: Option<Arc<dyn ReviewedSelection>>,
}

#[derive(uniffi::Object)]
pub struct AppAdapterSession {
    store: Arc<ProviderStore>,
    grants: Vec<AdapterCapability>,
    active: Mutex<Option<Active>>,
    series_owner: Option<Arc<dyn series::SeriesOwner>>,
}

#[uniffi::export]
impl ProviderStore {
    /// Called by the trusted embedder after its own policy decision. Never
    /// derive approved from an untrusted app's declaration alone.
    pub fn register_app_adapter(
        self: Arc<Self>,
        manifest: AdapterManifest,
        approved: Vec<AdapterCapability>,
    ) -> Result<Arc<AppAdapterSession>, MobileError> {
        Ok(Arc::new(AppAdapterSession {
            store: self,
            grants: negotiate(&manifest, approved)?,
            active: Mutex::new(Some(Active::default())),
            series_owner: None,
        }))
    }
}

impl AppAdapterSession {
    fn check(&self, capability: AdapterCapability) -> Result<(), MobileError> {
        if !self.grants.contains(&capability) {
            return Err(denied());
        }
        if self
            .active
            .lock()
            .map_err(|_| MobileError::Revoked)?
            .is_none()
        {
            return Err(MobileError::Revoked);
        }
        Ok(())
    }

    fn owns_analysis(&self, analysis: &Arc<AnalysisPermit>) -> Result<(), MobileError> {
        self.check(AdapterCapability::AnalyzeContent)?;
        let registered: Arc<dyn Stop> = analysis.clone();
        let handle = Arc::downgrade(&registered);
        let state = self.active.lock().map_err(|_| MobileError::Revoked)?;
        if state.as_ref().is_some_and(|s| s.operations.iter().any(|op| op.ptr_eq(&handle))) {
            Ok(())
        } else {
            Err(denied())
        }
    }

    fn issue<T: Stop + 'static>(
        &self,
        capability: AdapterCapability,
        prepare: impl FnOnce(&ProviderStore) -> Result<Arc<T>, MobileError>,
    ) -> Result<Arc<T>, MobileError> {
        self.check(capability)?;
        // Keystore callbacks can re-enter; never hold session state across preparation.
        self.track(prepare(&self.store)?)
    }

    fn track<T: Stop + 'static>(&self, permit: Arc<T>) -> Result<Arc<T>, MobileError> {
        let error = {
            let mut state = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = state.as_mut() {
                active.operations.retain(|p| p.strong_count() != 0);
                if active.operations.len() < MAX_PENDING {
                    let erased: Arc<dyn Stop> = permit.clone();
                    active.operations.push(Arc::downgrade(&erased));
                    return Ok(permit);
                }
                MobileError::Busy {
                    detail: "Close unused adapter operations".into(),
                }
            } else {
                MobileError::Revoked
            }
        };
        permit.stop();
        Err(error)
    }
}

#[uniffi::export]
impl AppAdapterSession {
    pub fn capabilities(&self) -> Vec<AdapterCapability> {
        match self.active.lock() {
            Ok(state) if state.is_some() => self.grants.clone(),
            _ => Vec::new(),
        }
    }

    /// Capture once before quoting the workflow. Disabled or implicit choices
    /// cannot participate. Every requested role needs its usual session grant.
    pub fn capture_role_fence(&self, roles: Vec<AppFunction>) -> Result<Arc<RoleFence>, MobileError> {
        use AdapterCapability::*;
        if !(1..=4).contains(&roles.len()) || roles.iter().enumerate().any(|(i, role)| {
            *role == AppFunction::Chat || roles[..i].contains(role)
        }) {
            return Err(denied());
        }
        let local_translation = self.grants.contains(&TranslateDocument)
            || self.grants.contains(&TranslateContent);
        if roles.contains(&AppFunction::Translation) {
            self.check([TranslateDocument, TranslateContent, ExternalDocument].into_iter()
                .find(|grant| self.grants.contains(grant)).ok_or_else(denied)?)?;
        }
        if roles.iter().any(|r| *r != AppFunction::Translation) { self.check(AnalyzeContent)?; }
        ensure_outside_runtime()?;
        let store = &self.store;
        let mut local = Vec::new();
        let mut external = Vec::new();
        {
            let _lock = ROUTE_WRITES.lock().map_err(|_| unavailable())?;
            let selections = profile::load(store.home.profile_dir()).map_err(|_| unavailable())?;
            for role in roles {
                let translation = role == AppFunction::Translation;
                match selections.selection(role.into()) {
                    AppModelSelection::Exact { .. } => {
                        if translation && !local_translation { return Err(denied()); }
                        local.push(Pin::capture(&store.home, &store.secrets, role.into())?.0);
                    }
                    selected @ AppModelSelection::External { .. } => {
                        let grant = if translation { ExternalDocument } else { ExternalAnalysis };
                        if !self.grants.contains(&grant) { return Err(denied()); }
                        external.push(ExternalRolePin::capture(&store.home, role.into(), selected)?);
                    }
                    _ => return Err(unavailable()),
                }
            }
        }
        self.track(Arc::new(RoleFence {
            local, external, secrets: store.secrets.clone(), cancelled: AtomicBool::new(false),
        }))
    }

    /// Independent grant. Translation or selection access alone cannot run these calls.
    pub fn prepare_analysis(
        &self,
        source_locale: String,
        target_locale: String,
        input: AnalysisInput,
        tasks: Vec<AnalysisPartition>,
    ) -> Result<Arc<AnalysisPermit>, MobileError> {
        self.issue(AdapterCapability::AnalyzeContent, |store| {
            analysis::prepare(store, source_locale, target_locale, input, tasks, Vec::new())
        })
    }

    /// Explicitly opt into external role handoff. Unlisted roles must have
    /// exact local pins. Never infer a replacement route after an error.
    pub fn prepare_external_analysis(
        &self,
        source_locale: String,
        target_locale: String,
        input: AnalysisInput,
        tasks: Vec<AnalysisPartition>,
        routes: Vec<ExternalAnalysisRoute>,
    ) -> Result<Arc<AnalysisPermit>, MobileError> {
        self.check(AdapterCapability::AnalyzeContent)?;
        if routes.is_empty() { return Err(denied()); }
        self.issue(AdapterCapability::ExternalAnalysis, |store| {
            analysis::prepare(store, source_locale, target_locale, input, tasks, routes)
        })
    }

    pub fn prepare_translation(
        &self,
        source_locale: String,
        target_locale: String,
        content: ContentFrame,
    ) -> Result<Arc<ContentPermit>, MobileError> {
        self.issue(AdapterCapability::TranslateContent, |s| {
            s.prepare_content_translation(source_locale, target_locale, content)
        })
    }

    pub fn prepare_document(
        &self,
        source_locale: String,
        target_locale: String,
        frame: LocalPageFrame,
    ) -> Result<Arc<LocalDocumentPermit>, MobileError> {
        self.issue(AdapterCapability::TranslateDocument, |s| {
            s.prepare_local_document_translation(source_locale, target_locale, frame)
        })
    }

    /// No dispatch. Compare the eventual document review to this reservation
    /// and re-confirm if any approved destination, budget or scope changes.
    pub fn preview_document_with_hints(
        &self, content: ContentFrame, analysis: Arc<AnalysisPermit>,
    ) -> Result<LocalDocumentReview, MobileError> {
        self.check(AdapterCapability::TranslateDocument)?;
        self.owns_analysis(&analysis)?;
        let (source, target, frame, _) = analysis.document_hints(content, true)?;
        let mut review = self.store.local_document(source, target, frame, Some(&[]))?.review();
        review.total_input_bytes += review.planned_requests * HINT_BYTES;
        Ok(review)
    }

    pub fn prepare_document_with_hints(
        &self, content: ContentFrame, analysis: Arc<AnalysisPermit>,
    ) -> Result<Arc<LocalDocumentPermit>, MobileError> {
        self.owns_analysis(&analysis)?;
        self.issue(AdapterCapability::TranslateDocument, |store| {
            let (source, target, frame, hints) = analysis.document_hints(content, false)?;
            store.local_document(source, target, frame, Some(&hints))
        })
    }

    pub fn preview_external_document_with_hints(
        &self, provider: String, account: String, model: String,
        content: ContentFrame, analysis: Arc<AnalysisPermit>,
    ) -> Result<ExternalDocumentReview, MobileError> {
        self.check(AdapterCapability::ExternalDocument)?;
        self.owns_analysis(&analysis)?;
        let (source, target, frame, _) = analysis.document_hints(content, true)?;
        let mut review = self.store.external_document(
            provider, account, model, source, target, frame, Some(&[]),
        )?.review();
        review.total_input_bytes += review.planned_requests * HINT_BYTES;
        Ok(review)
    }

    pub fn prepare_external_document_with_hints(
        &self, provider: String, account: String, model: String,
        content: ContentFrame, analysis: Arc<AnalysisPermit>,
    ) -> Result<Arc<ExternalDocumentPermit>, MobileError> {
        self.owns_analysis(&analysis)?;
        self.issue(AdapterCapability::ExternalDocument, |store| {
            let (source, target, frame, hints) = analysis.document_hints(content, false)?;
            store.external_document(provider, account, model, source, target, frame, Some(&hints))
        })
    }

    pub fn prepare_chat(&self, prompt: String) -> Result<Arc<LocalChatPermit>, MobileError> {
        self.issue(AdapterCapability::Chat, |s| s.prepare_local_chat(prompt))
    }

    pub fn prepare_external_chat(
        &self,
        provider: String,
        account: String,
        model: String,
        prompt: String,
    ) -> Result<Arc<ExternalChatPermit>, MobileError> {
        self.issue(AdapterCapability::ExternalChat, |s| {
            s.prepare_external_chat(provider, account, model, prompt)
        })
    }

    pub fn prepare_external_document(
        &self,
        provider: String,
        account: String,
        model: String,
        source_locale: String,
        target_locale: String,
        frame: LocalPageFrame,
    ) -> Result<Arc<ExternalDocumentPermit>, MobileError> {
        self.issue(AdapterCapability::ExternalDocument, |s| {
            s.prepare_external_document_translation(
                provider,
                account,
                model,
                source_locale,
                target_locale,
                frame,
            )
        })
    }

    pub fn offer_selection(
        &self,
        selection: Arc<dyn ReviewedSelection>,
    ) -> Result<(), MobileError> {
        self.check(AdapterCapability::ReviewedSelection)?;
        let mut state = self.active.lock().map_err(|_| MobileError::Revoked)?;
        let active = state.as_mut().ok_or(MobileError::Revoked)?;
        if active.selection.is_some() {
            return Err(MobileError::Busy {
                detail: "Selection already offered".into(),
            });
        }
        active.selection = Some(selection);
        Ok(())
    }

    /// Consumes the offer on every attempt. A separate review is still
    /// required to execute the returned permit.
    pub fn prepare_selection(
        &self,
        expected: ContentSource,
        source_locale: String,
        target_locale: String,
    ) -> Result<Arc<ContentPermit>, MobileError> {
        self.check(AdapterCapability::ReviewedSelection)?;
        self.check(AdapterCapability::TranslateContent)?;
        let selection = self
            .active
            .lock()
            .map_err(|_| MobileError::Revoked)?
            .as_mut()
            .ok_or(MobileError::Revoked)?
            .selection
            .take()
            .ok_or_else(denied)?;
        let content = selection.take_selection().map_err(|_| denied())?;
        if content.source != expected {
            return Err(denied());
        }
        self.prepare_translation(source_locale, target_locale, content)
    }

    pub fn revoke(&self) {
        let retired = self.active.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(active) = retired {
            for permit in active.operations.into_iter().filter_map(|p| p.upgrade()) {
                permit.stop();
            }
        }
    }
}

impl Drop for AppAdapterSession {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AdapterCapability::*;

    #[test]
    fn role_fence_rejects_restored_assignments_between_permits()
        -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    {
        use crate::{
            AppModelChoice, secrets::test_support::MemoryKeystore, types::{ProviderKind, ProviderRoute},
        };
        use AppFunction::{Translation, Verification};
        let dir = tempfile::tempdir()?;
        let store = ProviderStore::new(dir.path().to_str().ok_or("path")?.into(), MemoryKeystore::new())?;
        let route = ProviderRoute {
            id: "fence-fixture".into(), kind: ProviderKind::OpenAiCompatible,
            base_url: "https://example.invalid/v1".into(), default_model: "first".into(),
            has_secret: false, active: false,
        };
        {
            let _lock = ROUTE_WRITES.lock().map_err(|_| "lock")?;
            let prepared = store.prepare(&route, b"synthetic-fixture-key", &[])?;
            store.persist_prepared(prepared)?;
        }
        store.set_route_models(route.id.clone(), vec!["first".into(), "second".into()])?;
        let local = |model: &str| AppModelChoice::Exact {
            provider: route.id.clone(), model: model.into(),
        };
        let external = |model: &str| AppModelChoice::External {
            provider: "chatgpt-plan".into(), account: "a".repeat(64), model: model.into(),
        };
        store.set_app_model_assignment(Translation, local("first"))?;
        store.set_app_model_assignment(Verification, external("gpt-a"))?;
        let grants = vec![TranslateDocument, AnalyzeContent, ExternalAnalysis];
        let manifest = || AdapterManifest {
            contract_version: 1, app_id: "dev.harw.fixture".into(), requested: grants.clone(),
        };
        let limited = store.clone().register_app_adapter(manifest(), vec![TranslateDocument, AnalyzeContent])?;
        assert!(limited.capture_role_fence(vec![Translation, Verification]).is_err());
        let session = store.clone().register_app_adapter(manifest(), grants.clone())?;
        for roles in [vec![], vec![AppFunction::Chat], vec![Verification, Verification]] {
            assert!(session.capture_role_fence(roles).is_err());
        }

        // No verification permit exists yet. A fresh snapshot alone would
        // see the original name after each of these assignment round trips.
        let capture = || session.capture_role_fence(vec![Translation, Verification]);
        let quoted = capture()?;
        let translation_only = session.capture_role_fence(vec![Translation])?;
        assert!(quoted.is_current());
        store.set_app_model_assignment(Verification, external("gpt-b"))?;
        store.set_app_model_assignment(Verification, external("gpt-a"))?;
        assert!(!quoted.is_current());
        assert!(translation_only.is_current());
        let next = capture()?;
        assert!(next.is_current());
        store.set_app_model_assignment(Translation, local("second"))?;
        store.set_app_model_assignment(Translation, local("first"))?;
        assert!(!next.is_current() && !translation_only.is_current());
        let config = capture()?;
        store.set_route_models(route.id.clone(), vec!["first".into()])?;
        assert!(!config.is_current());
        let cancelled = capture()?;
        cancelled.cancel();
        assert!(!cancelled.is_current());
        let last = capture()?;
        assert!(last.is_current());
        session.revoke();
        assert!(!last.is_current() && capture().is_err());
        Ok(())
    }

    #[test]
    fn declarations_are_not_grants() {
        let mut m = AdapterManifest {
            contract_version: 1,
            app_id: "dev.harw.ready".into(),
            requested: vec![Chat, TranslateContent],
        };
        assert!(negotiate(&m, vec![]).unwrap().is_empty());
        assert!(negotiate(&m, vec![Chat]).unwrap() == vec![Chat]);
        assert!(negotiate(&m, vec![ExternalChat]).is_err());
        assert!(negotiate(&m, vec![Chat, Chat]).is_err());
        m.contract_version = 2;
        assert!(negotiate(&m, vec![]).is_err());
        m.contract_version = 1;
        m.app_id = "../app".into();
        assert!(negotiate(&m, vec![]).is_err());
    }
}
