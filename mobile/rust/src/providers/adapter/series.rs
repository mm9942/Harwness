//! Session-scoped private translation hints. Ordinary adapter registration
//! has no owner. Only the trusted Rust embedder can install one at creation.
use super::{AdapterCapability, AppAdapterSession, AdapterManifest, AppFunction, ContentFrame,
    ExternalDocumentPermit, ExternalRolePin, LocalDocumentPermit, LocalPageFrame, Pin,
    ProviderStore, ROUTE_WRITES, RoleFence, denied, unavailable};
use crate::{AnalysisPermit, AnalysisReview, ContentSource, ContinuityKind, LocalPageLiteral,
    LocalPageRole, types::MobileError};
use crate::providers::analysis::{Hint, plain};
use harw_config::app_models::{AppModelRole, AppModelSelection};
use harw_protocol::app_adapter::series::{Access, Document};
use serde::Serialize;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

#[cfg(feature = "paired-app-owner")]
pub(crate) mod handoff;

/// One instance per authenticated session. Resolve from the approved owner
/// journal and the current local foreground capture, never from request
/// fields alone. No network or UI callbacks on the provider admission path.
/// Return None on any stale account, permit, source, frontier or scope.
/// Reviewed values must come from independently witnessed series lookups
/// under this exact context. Resolve historical ages only at the approved
/// event and both relationship names under their own authorized senses.
pub trait SeriesOwner: Send + Sync {
    fn current(&self, expected: &Document) -> Option<Access>;
    /// Check the exact foreground slots against the independently issued
    /// Browser or Reader projection, before any curated value is requested.
    fn permits_frame(&self, _access: &Access, _source: ContentSource, _frame: &LocalPageFrame)
        -> bool { false }
    fn reviewed(&self, access: &Access) -> Option<Vec<SeriesValue>>;
}

/// Targets stay local. Only the short labels of the current literal and
/// its verified translation decision are eligible for a model payload.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeriesValue {
    Term { #[serde(skip)] slot: u64, source: String, rendering: String },
    Relation {
        #[serde(skip)] slot: u64, subject: String,
        #[serde(skip)] other_slot: u64, other: String, relation: ContinuityKind,
    },
    AgeAtEvent { #[serde(skip)] slot: u64, subject: String, years: u8 },
}

impl SeriesValue {
    pub(in crate::providers) fn applies(&self, rows: &[LocalPageLiteral]) -> bool {
        let has = |id| rows.iter().any(|row| row.id == id);
        match self {
            Self::Term { slot, .. } | Self::AgeAtEvent { slot, .. } => has(*slot),
            Self::Relation { slot, other_slot, .. } => has(*slot) && has(*other_slot),
        }
    }

    fn valid(&self, review: &AnalysisReview, frame: &LocalPageFrame) -> bool {
        let short = |s: &str| s.len() <= 128 && s.trim() == s && plain(s);
        review.requests.iter().any(|request| {
            let part = request.partition;
            let start = part.first as usize;
            let Some(rows) = frame.literals.get(start..start.saturating_add(part.count as usize))
                else { return false; };
            let anchor = |slot: u64, name: &str| {
                short(name) && rows.iter().any(|r| {
                    r.id == slot && matches!(r.role,
                        LocalPageRole::Heading | LocalPageRole::Prose | LocalPageRole::Footnote)
                        && r.text.find(name).is_some_and(|pos| r.text.rfind(name) == Some(pos))
                })
            };
            match self {
                Self::Term { slot, source, rendering } =>
                    part.role == AppFunction::Terminology && short(rendering) && anchor(*slot, source),
                Self::Relation { slot, subject, other_slot, other, .. } =>
                    part.role == AppFunction::Continuity && subject != other
                        && anchor(*slot, subject) && anchor(*other_slot, other),
                Self::AgeAtEvent { slot, subject, .. } =>
                    part.role == AppFunction::Continuity && anchor(*slot, subject),
            }
        })
    }
}

impl ProviderStore {
    /// No UniFFI constructor or callback for this authority.
    pub(crate) fn register_app_adapter_with_series(
        self: Arc<Self>, manifest: AdapterManifest, approved: Vec<AdapterCapability>,
        owner: Box<dyn SeriesOwner>,
    ) -> Result<Arc<AppAdapterSession>, MobileError> {
        let mut session = self.register_app_adapter(manifest, approved)?;
        Arc::get_mut(&mut session).ok_or_else(denied)?.series_owner = Some(Arc::from(owner));
        Ok(session)
    }
}

fn field(h: &mut blake3::Hasher, value: &str) {
    h.update(&(value.len() as u64).to_be_bytes());
    h.update(value.as_bytes());
}

fn recipient(provider: &str, model: &str, endpoint: &str, account: Option<&str>) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("harwness.series.translation-recipient.v1");
    h.update(&[u8::from(account.is_some())]);
    for value in [provider, model, endpoint, account.unwrap_or_default()] { field(&mut h, value); }
    *h.finalize().as_bytes()
}

fn document(review: &AnalysisReview, frame: &LocalPageFrame, route: [u8; 32])
    -> Result<Document, MobileError>
{
    let mut source = blake3::Hasher::new_derive_key("harwness.series.foreground.v1");
    source.update(&[match review.source { ContentSource::Page => 1, ContentSource::Passage => 2 }]);
    for s in [&frame.surface, &frame.navigation, &review.source_locale, &review.target_locale] {
        field(&mut source, s);
    }
    source.update(&frame.epoch.to_be_bytes());
    source.update(&frame.revision.to_be_bytes());
    for row in &frame.literals {
        source.update(&row.id.to_be_bytes());
        source.update(&row.group.to_be_bytes());
        field(&mut source, row.role.name());
        source.update(blake3::hash(row.text.as_bytes()).as_bytes());
    }
    let mut roles = blake3::Hasher::new_derive_key("harwness.series.analysis-roles.v1");
    for row in &review.requests {
        roles.update(&[match row.partition.role {
            AppFunction::Terminology => 1,
            AppFunction::Continuity => 2,
            _ => return Err(denied()),
        }]);
        roles.update(&row.partition.first.to_be_bytes());
        roles.update(&row.partition.count.to_be_bytes());
        roles.update(&recipient(&row.provider, &row.model, &row.endpoint, row.account.as_deref()));
    }
    Ok(Document {
        review_id: review.review_id, source: *source.finalize().as_bytes(),
        roles: *roles.finalize().as_bytes(), recipient: route,
    })
}

/// Independent owner-side capture from the approved native review and
/// foreground frame. Use the actual document recipient from the preview.
/// The owner must also pin the matching session and live account lease.
pub fn series_document(
    review: &AnalysisReview, content: &ContentFrame, provider: &str, model: &str,
    endpoint: &str, account: Option<&str>,
) -> Result<Document, MobileError> {
    if review.source != content.source || provider.is_empty() || model.is_empty()
        || account.is_some() != endpoint.is_empty() || account == Some("")
    {
        return Err(denied());
    }
    document(review, &content.frame, recipient(provider, model, endpoint, account))
}

/// A failed live check retires the entire document, including queued batches.
pub(in crate::providers) struct SeriesPermit {
    owner: Arc<dyn SeriesOwner>,
    access: Access,
    analysis: Arc<AnalysisPermit>,
    fence: Arc<RoleFence>,
    retired: AtomicBool,
}

impl SeriesPermit {
    pub(in crate::providers) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    pub(in crate::providers) fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        if !self.analysis.series_current() || !self.fence.is_current()
            || self.owner.current(&self.access.document) != Some(self.access)
        {
            self.retire();
            return false;
        }
        self.analysis.series_current() && !self.retired.load(Ordering::Acquire)
    }
}

struct Prepared {
    source: String,
    target: String,
    frame: LocalPageFrame,
    hints: Vec<Hint>,
    permit: Arc<SeriesPermit>,
}

impl AppAdapterSession {
    fn series_inputs(
        &self, content: ContentFrame, analysis: Arc<AnalysisPermit>,
        external: Option<(&str, &str, &str)>,
    ) -> Result<Prepared, MobileError> {
        let owner = self.series_owner.clone().ok_or_else(denied)?;
        self.owns_analysis(&analysis)?;
        let review = analysis.review();
        let mut roles = vec![AppFunction::Translation];
        for request in &review.requests {
            let role = request.partition.role;
            if !roles.contains(&role) { roles.push(role); }
        }
        let fence = self.capture_role_fence(roles)?;
        let route = {
            let _lock = ROUTE_WRITES.lock().map_err(|_| unavailable())?;
            if let Some((provider, account, model)) = external {
                let selection = AppModelSelection::External {
                    provider: provider.into(), account: account.into(), model: model.into(),
                };
                ExternalRolePin::capture(&self.store.home, AppModelRole::Translation, selection)?;
                recipient(provider, model, "", Some(account))
            } else {
                let (pin, _) = Pin::capture(&self.store.home, &self.store.secrets, AppModelRole::Translation)?;
                recipient(&pin.target.provider, &pin.target.id, &pin.endpoint, None)
            }
        };
        // Validate the exact fresh snapshot, then consume the sealed analysis once.
        let (source, target, frame, transient) = analysis.document_hints(content, false)?;
        let expected = document(&review, &frame, route)?;
        let access = owner.current(&expected).filter(|a| a.matches(&expected)).ok_or_else(denied)?;
        if !owner.permits_frame(&access, review.source, &frame) { return Err(denied()); }
        let permit = Arc::new(SeriesPermit {
            owner, access, analysis, fence, retired: AtomicBool::new(false),
        });
        if !permit.current() { return Err(denied()); }
        let values = permit.owner.reviewed(&access).ok_or_else(denied)?;
        if values.len() > 8 || values.iter().any(|v| !v.valid(&review, &frame)) || !permit.current() {
            return Err(denied());
        }
        let mut hints: Vec<_> = values.into_iter().map(|value| Hint::Reviewed { value }).collect();
        hints.extend(transient);
        Ok(Prepared { source, target, frame, hints, permit })
    }
}

#[uniffi::export]
impl AppAdapterSession {
    /// Explicit opt-in only. The normal document review, reservation and
    /// foreground confirmation are still required before any dispatch.
    pub fn prepare_document_with_series(
        &self, content: ContentFrame, analysis: Arc<AnalysisPermit>,
    ) -> Result<Arc<LocalDocumentPermit>, MobileError> {
        self.issue(AdapterCapability::TranslateDocument, |store| {
            let p = self.series_inputs(content, analysis, None)?;
            let mut doc = store.local_document(p.source, p.target, p.frame, Some(&p.hints))?;
            let review = doc.review();
            if recipient(&review.provider, &review.model, &review.endpoint, None)
                != p.permit.access.document.recipient || !p.permit.current() { return Err(denied()); }
            Arc::get_mut(&mut doc).ok_or_else(denied)?.series = Some(p.permit);
            Ok(doc)
        })
    }

    pub fn prepare_external_document_with_series(
        &self, provider: String, account: String, model: String, content: ContentFrame,
        analysis: Arc<AnalysisPermit>,
    ) -> Result<Arc<ExternalDocumentPermit>, MobileError> {
        self.issue(AdapterCapability::ExternalDocument, |store| {
            let p = self.series_inputs(content, analysis, Some((&provider, &account, &model)))?;
            let mut doc = store.external_document(provider, account, model,
                p.source, p.target, p.frame, Some(&p.hints))?;
            if !p.permit.current() { return Err(denied()); }
            Arc::get_mut(&mut doc).ok_or_else(denied)?.series = Some(p.permit);
            Ok(doc)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisInput, AnalysisPartition, AppModelChoice, ExternalAnalysisRoute,
        secrets::test_support::MemoryKeystore};
    use std::sync::Mutex;

    struct Fixture(Arc<Mutex<Option<Access>>>);

    impl SeriesOwner for Fixture {
        fn current(&self, _: &Document) -> Option<Access> {
            *self.0.lock().unwrap()
        }
        fn permits_frame(&self, _: &Access, _: ContentSource, _: &LocalPageFrame) -> bool { true }
        fn reviewed(&self, access: &Access) -> Option<Vec<SeriesValue>> {
            if self.current(&access.document) != Some(*access) { return None; }
            Some(vec![SeriesValue::Term {
                slot: 77, source: "花".into(), rendering: "Hana".into(),
            }])
        }
    }

    fn content() -> ContentFrame {
        ContentFrame { source: ContentSource::Page, frame: LocalPageFrame {
            surface: "private-tab".into(), navigation: "private-visit".into(),
            epoch: 1, revision: 2, literals: vec![LocalPageLiteral {
                id: 77, group: 77, role: LocalPageRole::Prose, text: "花です".into(),
            }],
        }}
    }

    #[test]
    fn series_permit_binds_session_partition_account_and_every_external_send()
        -> Result<(), Box<dyn std::error::Error + Send + Sync>>
    {
        use AdapterCapability::{AnalyzeContent, ExternalAnalysis, ExternalDocument, TranslateDocument};
        let dir = tempfile::tempdir()?;
        let store = ProviderStore::new(dir.path().to_str().ok_or("path")?.into(), MemoryKeystore::new())?;
        let grants = vec![AnalyzeContent, ExternalAnalysis, ExternalDocument, TranslateDocument];
        let manifest = || AdapterManifest {
            contract_version: 1, app_id: "dev.harw.series".into(), requested: grants.clone(),
        };
        let provider = "chatgpt-plan".to_owned();
        let account = "a".repeat(64);
        let choice = |model: &str| AppModelChoice::External {
            provider: provider.clone(), account: account.clone(), model: model.into(),
        };
        store.set_app_model_assignment(AppFunction::Translation, choice("gpt-d"))?;
        store.set_app_model_assignment(AppFunction::Terminology, choice("gpt-t"))?;
        let state = Arc::new(Mutex::new(None));
        let register = || store.clone().register_app_adapter_with_series(
            manifest(), grants.clone(), Box::new(Fixture(state.clone())),
        );
        let session = register()?;
        let ordinary = store.clone().register_app_adapter(manifest(), grants.clone())?;
        let input = || AnalysisInput { content: content(), translation: vec![] };
        let analyze = |s: &AppAdapterSession| -> Result<Arc<AnalysisPermit>, MobileError> {
            let task = AnalysisPartition { role: AppFunction::Terminology, first: 0, count: 1 };
            let route = ExternalAnalysisRoute { role: task.role, provider: provider.clone(),
                account: account.clone(), model: "gpt-t".into() };
            let a = s.prepare_external_analysis("ja".into(), "de".into(), input(), vec![task], vec![route])?;
            let batch = a.take_confirmed_batch(a.review(), 0, input())?;
            a.accept_batch(input(), batch.receipt, r#"{"terms":[]}"#.into(), 2)?;
            a.finish_confirmed(input())?;
            Ok(a)
        };
        let prepare = |s: &AppAdapterSession, a: Arc<AnalysisPermit>| {
            s.prepare_external_document_with_series(
                provider.clone(), account.clone(), "gpt-d".into(), content(), a,
            )
        };
        assert!(prepare(&ordinary, analyze(&ordinary)?).is_err());
        assert!(prepare(&session, analyze(&session)?).is_err());
        let authorize = |a: &AnalysisPermit| -> Result<Access, MobileError> {
            let document = series_document(&a.review(), &content(), &provider, "gpt-d", "", Some(&account))?;
            let access = Access {
                document, session: [1;32], account: [2;32], owner: 1, device: 2, profile: 3,
                tenant: 4, workspace: 5, installation: 6, channel_epoch: 1, instance: 7,
                project: 8, series: 9, work: 10, edition: 11, incarnation: 1, source_revision: 2,
                graph_revision: 1, grant_epoch: 1, job: 3, operation: 4, claim_epoch: 1,
                permit_ref: 5, manifest: [3;32], projection: [4;32], execution: [5;32],
                context: [6;32], read_reviewed: true, retain_reviewed: false,
            };
            *state.lock().unwrap() = Some(access);
            Ok(access)
        };
        let a = analyze(&session)?;
        let off = Access { read_reviewed: false, ..authorize(&a)? };
        *state.lock().unwrap() = Some(off);
        assert!(prepare(&session, a).is_err());
        let a = analyze(&session)?;
        let mut stale = authorize(&a)?;
        stale.document.source = [42;32];
        *state.lock().unwrap() = Some(stale);
        assert!(prepare(&session, a).is_err());

        let a = analyze(&session)?;
        let access = authorize(&a)?;
        let other = register()?;
        assert!(prepare(&other, a.clone()).is_err());
        let wrong_role = SeriesValue::AgeAtEvent { slot: 77, subject: "花".into(), years: 17 };
        assert!(!wrong_role.valid(&a.review(), &content().frame));
        let doc = prepare(&session, a.clone())?;
        assert!(prepare(&session, a).is_err());
        let batch = doc.take_confirmed_batch(content().frame, 0)?;
        assert!(batch.input_json.contains("Hana"));
        for secret in ["private-tab", "private-visit", "slot", account.as_str()] {
            assert!(!batch.input_json.contains(secret));
        }
        *state.lock().unwrap() = Some(Access { account: [9;32], ..access });
        assert!(!doc.is_current(content().frame));
        *state.lock().unwrap() = Some(access);
        assert!(!doc.is_current(content().frame));
        assert!(doc.accept_batch(content().frame, 0, r#"{"values":["Hana"]}"#.into(), 2).is_err());

        let a = analyze(&session)?;
        authorize(&a)?;
        let doc = prepare(&session, a)?;
        store.set_app_model_assignment(AppFunction::Terminology, choice("gpt-other"))?;
        store.set_app_model_assignment(AppFunction::Terminology, choice("gpt-t"))?;
        assert!(doc.take_confirmed_batch(content().frame, 0).is_err());
        let a = analyze(&session)?;
        authorize(&a)?;
        let doc = prepare(&session, a)?;
        let mut moved = content().frame;
        moved.revision += 1;
        assert!(!doc.is_current(moved));
        assert!(doc.take_confirmed_batch(content().frame, 0).is_err());

        let a = analyze(&session)?;
        authorize(&a)?;
        let doc = prepare(&session, a)?;
        session.revoke();
        assert!(!doc.is_current(content().frame));

        // Exercise the local API compiler and its exact dispatch guard
        // without submitting an HTTP request.
        let local = register()?;
        let route = crate::types::ProviderRoute {
            id: "series-fixture".into(), kind: crate::types::ProviderKind::OpenAiCompatible,
            base_url: "https://example.invalid/v1".into(), default_model: "first".into(),
            has_secret: false, active: false,
        };
        {
            let _lock = ROUTE_WRITES.lock().map_err(|_| "lock")?;
            let prepared = store.prepare(&route, b"synthetic-fixture-key", &[])?;
            store.persist_prepared(prepared)?;
        }
        store.set_route_models(route.id.clone(), vec!["first".into()])?;
        store.set_app_model_assignment(AppFunction::Translation, AppModelChoice::Exact {
            provider: route.id.clone(), model: "first".into(),
        })?;
        let a = analyze(&local)?;
        let review = local.preview_document_with_hints(content(), a.clone())?;
        let document = series_document(&a.review(), &content(), &review.provider,
            &review.model, &review.endpoint, None)?;
        *state.lock().unwrap() = Some(Access { document, session: [99;32], ..access });
        let local_doc = local.prepare_document_with_series(content(), a)?;
        assert!(local_doc.review().total_input_bytes <= review.total_input_bytes);
        let gate = local_doc.series.as_ref().ok_or("missing local permit")?;
        assert!(gate.current());
        *state.lock().unwrap() = None;
        assert!(!gate.current());
        local_doc.cancel();
        Ok(())
    }
}
