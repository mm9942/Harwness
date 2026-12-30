//! Version-one embedded content contract. The host captures the visible source
//! before review, again before sending and again on its application thread.
//! A candidate never grants access to a book, tab, agent, or persistence.
use super::{
    LocalPageCandidate, LocalPageFrame, LocalPagePatch, LocalPagePermit, LocalTranslationPermit,
    LocalTranslationReview, ProviderStore, internal,
};
use crate::types::MobileError;
use harw_frontend_ir::live::{self, Plan};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ContentSource {
    Passage,
    Page,
}

/// Reuse the live IR wire shape. For passages, surface and navigation are
/// opaque book and selection identities. Use nonzero epoch/revision and
/// increasing segment IDs, with group = id for ungrouped literals.
#[derive(uniffi::Record)]
pub struct ContentFrame {
    pub source: ContentSource,
    pub frame: LocalPageFrame,
}

struct Binding {
    source: ContentSource,
    plan: Plan,
    cancelled: AtomicBool,
}

impl Binding {
    fn capture(content: &ContentFrame) -> Result<Self, MobileError> {
        let plan =
            live::lower(content.frame.snapshot()).map_err(|_| internal("Invalid content frame"))?;
        Ok(Self {
            source: content.source,
            plan,
            cancelled: AtomicBool::new(false),
        })
    }

    fn current(&self, fresh: &ContentFrame) -> bool {
        self.source == fresh.source
            && self.plan.snapshot() == &fresh.frame.snapshot()
            && !self.cancelled.load(Ordering::Acquire)
    }

    fn passage_result(
        &self,
        value: super::LocalTranslationCandidate,
    ) -> Result<Compiled, MobileError> {
        let patch = self.plan.compile(self.plan.snapshot(), value.values)
            .map_err(|_| internal("Invalid passage output"))?;
        Ok(Compiled::local(patch, value.input_tokens, value.output_tokens))
    }
}

enum Route {
    Passage(Arc<LocalTranslationPermit>),
    Page(Arc<LocalPagePermit>),
}

#[derive(uniffi::Object)]
pub struct ContentPermit {
    binding: Arc<Binding>,
    route: Route,
}

#[uniffi::export]
impl ProviderStore {
    /// Preparing does not execute. Display the exact source and review before
    /// requesting a new user confirmation. Never substitute a remote route.
    pub fn prepare_content_translation(
        &self,
        source_locale: String,
        target_locale: String,
        content: ContentFrame,
    ) -> Result<Arc<ContentPermit>, MobileError> {
        let binding = Arc::new(Binding::capture(&content)?);
        let route = match content.source {
            ContentSource::Passage => Route::Passage(
                self.prepare_local_translation(
                    source_locale,
                    target_locale,
                    content
                        .frame
                        .literals
                        .into_iter()
                        .map(|lit| lit.text)
                        .collect(),
                )?,
            ),
            ContentSource::Page => Route::Page(self.prepare_local_page_translation(
                source_locale,
                target_locale,
                content.frame,
            )?),
        };
        Ok(Arc::new(ContentPermit { binding, route }))
    }
}

#[uniffi::export]
impl ContentPermit {
    pub fn review(&self) -> LocalTranslationReview {
        match &self.route {
            Route::Passage(p) => p.review(),
            Route::Page(p) => p.review(),
        }
    }

    pub fn cancel(&self) {
        self.binding.cancelled.store(true, Ordering::Release);
        match &self.route {
            Route::Passage(p) => p.cancel(),
            Route::Page(p) => p.cancel(),
        }
    }

    /// The underlying permits enforce single use, route pinning and expiry.
    pub fn execute_confirmed(
        self: Arc<Self>,
        fresh: ContentFrame,
    ) -> Result<Arc<ContentCandidate>, MobileError> {
        if !self.binding.current(&fresh) {
            self.cancel();
            return Err(internal("Stale content before send"));
        }
        let result = match &self.route {
            Route::Passage(p) => self.binding.passage_result(p.execute_confirmed()?)?,
            Route::Page(p) => p.compile_page(fresh.frame)?,
        };
        let source = self.binding.source;
        Ok(ContentCandidate::seal(source, result, move || {
            !self.binding.cancelled.load(Ordering::Acquire) && match &self.route {
                Route::Passage(p) => p.route_current(),
                Route::Page(p) => p.route_current(),
            }
        }))
    }
}

/// Derived only from live::Patch. No plaintext source or renderer capability.
#[derive(uniffi::Record)]
pub struct RendererLiteral {
    pub id: u64,
    pub group: u64,
    pub role: super::LocalPageRole,
    /// BLAKE3 of the exact source UTF-8 bytes, always 32 bytes.
    pub source_digest: Vec<u8>,
    pub value: String,
}

#[derive(uniffi::Record)]
pub struct RendererUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(uniffi::Record)]
pub struct RendererProjection {
    pub source: ContentSource,
    pub surface: String,
    pub navigation: String,
    pub epoch: u64,
    pub revision: u64,
    pub literals: Vec<RendererLiteral>,
    // External usage is owned by the embedding provider.
    pub usage: Option<RendererUsage>,
}

pub(super) struct Compiled {
    bound_only: bool,
    patch: live::Patch,
    usage: Option<RendererUsage>,
}

impl Compiled {
    pub(super) fn local(patch: live::Patch, input_tokens: u64, output_tokens: u64) -> Self {
        Self { patch, bound_only: false, usage: Some(RendererUsage { input_tokens, output_tokens }) }
    }

    pub(super) fn external(patch: live::Patch) -> Self {
        Self { patch, bound_only: false, usage: None }
    }

    pub(super) fn bound(mut self) -> Self {
        self.bound_only = true;
        self
    }

    fn matches(&self, current: &live::Snapshot) -> bool {
        current.document == self.patch.document
            && current.slots.iter().copied().eq(self.patch.literals.iter().map(|p| p.slot))
    }

    pub(super) fn bound_page(self, fresh: &LocalPageFrame) -> Result<RendererProjection, MobileError> {
        if !self.bound_only || !self.matches(&fresh.snapshot()) {
            return Err(internal("Bound renderer projection mismatch"));
        }
        Ok(self.projection(ContentSource::Page))
    }

    pub(super) fn detached_patches(self) -> Result<Vec<LocalPagePatch>, MobileError> {
        if self.bound_only {
            return Err(internal("Bound projection required"));
        }
        Ok(self.patch.literals.into_iter().map(|p| LocalPagePatch {
            id: p.slot.id, group: p.slot.group, role: p.slot.role.into(), value: p.value,
        }).collect())
    }

    pub(super) fn detached(self) -> Result<LocalPageCandidate, MobileError> {
        let usage = self.usage.as_ref().ok_or_else(|| internal("External usage unavailable"))?;
        Ok(LocalPageCandidate {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            patches: self.detached_patches()?,
        })
    }

    fn projection(self, source: ContentSource) -> RendererProjection {
        let doc = self.patch.document;
        RendererProjection {
            source, surface: doc.surface, navigation: doc.navigation,
            epoch: doc.epoch, revision: doc.revision, usage: self.usage,
            literals: self.patch.literals.into_iter().map(|p| RendererLiteral {
                id: p.slot.id, group: p.slot.group, role: p.slot.role.into(),
                source_digest: p.slot.source_digest.to_vec(), value: p.value,
            }).collect(),
        }
    }
}

#[derive(uniffi::Object)]
pub struct ContentCandidate {
    source: ContentSource,
    // Retain the permit. Route validation must run off the UI thread.
    active: Box<dyn Fn() -> bool + Send + Sync>,
    result: Mutex<Option<Compiled>>,
}

impl ContentCandidate {
    fn seal(
        source: ContentSource, result: Compiled,
        active: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self { source, active: Box::new(active), result: Mutex::new(Some(result)) })
    }

    fn consume(&self, fresh: ContentFrame) -> Result<Compiled, MobileError> {
        // Consume first, including on mismatch, cancellation or expiry.
        let result = self.result.lock().map_err(|_| internal("Content lock unavailable"))?
            .take().ok_or_else(|| internal("Content already consumed"))?;
        let current = fresh.frame.snapshot();
        if self.source != fresh.source || !result.matches(&current) || !(self.active)()
        {
            return Err(internal("Stale content after execution"));
        }
        Ok(result)
    }
}

#[uniffi::export]
impl ContentCandidate {
    /// Compatibility projection for detached local values only.
    pub fn take_if_current(&self, fresh: ContentFrame) -> Result<LocalPageCandidate, MobileError> {
        let result = self.consume(fresh)?;
        result.detached()
    }

    /// Shares the same take with the legacy method. The host must still
    /// authorize and atomically compare all bindings during renderer commit.
    pub fn take_bound_if_current(&self, fresh: ContentFrame) -> Result<RendererProjection, MobileError> {
        Ok(self.consume(fresh)?.projection(self.source))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{LocalPageLiteral, LocalPageRole, LocalTranslationCandidate};
    use super::*;

    fn sample() -> ContentFrame {
        ContentFrame {
            source: ContentSource::Passage,
            frame: LocalPageFrame {
                surface: "book".into(),
                navigation: "piece".into(),
                epoch: 1,
                revision: 1,
                literals: vec![LocalPageLiteral {
                    id: 7,
                    group: 7,
                    role: LocalPageRole::Prose,
                    text: "Hello".into(),
                }],
            },
        }
    }

    fn candidate() -> Arc<ContentCandidate> {
        let binding = Arc::new(Binding::capture(&sample()).unwrap());
        let result = binding
            .passage_result(LocalTranslationCandidate {
                values: vec!["Hallo".into()],
                input_tokens: 3,
                output_tokens: 4,
            })
            .unwrap();
        ContentCandidate::seal(binding.source, result, move || {
            !binding.cancelled.load(Ordering::Acquire)
        })
    }

    #[test]
    fn projection_retains_source_identity_and_consumes_both_views() {
        let c = candidate();
        let out = c.take_bound_if_current(sample()).unwrap();
        assert!(out.source == ContentSource::Passage);
        assert_eq!((out.surface.as_str(), out.navigation.as_str(), out.epoch, out.revision),
                   ("book", "piece", 1, 1));
        let lit = &out.literals[0];
        assert_eq!((lit.id, lit.group, lit.value.as_str()), (7, 7, "Hallo"));
        assert!(matches!(lit.role, LocalPageRole::Prose));
        assert_eq!(lit.source_digest, blake3::hash(b"Hello").as_bytes().to_vec());
        assert_eq!(out.usage.unwrap().output_tokens, 4);
        assert!(c.take_if_current(sample()).is_err());
    }

    #[test]
    fn every_bound_anchor_is_checked_before_take() {
        for change in 0..9 {
            let mut fresh = sample();
            let f = &mut fresh.frame;
            match change {
                0 => f.surface.push('2'),
                1 => f.navigation.push('2'),
                2 => f.epoch += 1,
                3 => f.revision += 1,
                4 => f.literals[0].id += 1,
                5 => f.literals[0].group += 1,
                6 => f.literals[0].role = LocalPageRole::Label,
                7 => f.literals[0].text.push('!'),
                _ => f.literals.clear(),
            }
            let c = candidate();
            assert!(c.take_bound_if_current(fresh).is_err());
            assert!(c.take_bound_if_current(sample()).is_err());
        }
    }

    #[test]
    fn bound_local_cannot_downgrade_to_detached_values() {
        let f = sample().frame.snapshot();
        let patch = live::lower(f.clone()).unwrap().compile(&f, vec!["Wert".into()]).unwrap();
        let c = ContentCandidate::seal(ContentSource::Page, Compiled::local(patch, 3, 4).bound(), || true);
        let page = || ContentFrame { source: ContentSource::Page, frame: sample().frame };
        assert!(c.take_if_current(page()).is_err());
        assert!(c.take_bound_if_current(page()).is_err());
    }

    #[test]
    fn external_has_no_invented_usage_and_no_detached_take() {
        let external = || {
            let f = sample().frame.snapshot();
            let patch = live::lower_document(f.clone()).unwrap().compile(&f, vec!["Wert".into()]).unwrap();
            ContentCandidate::seal(ContentSource::Page, Compiled::external(patch).bound(), || true)
        };
        let page = || ContentFrame { source: ContentSource::Page, frame: sample().frame };
        assert!(external().take_bound_if_current(page()).unwrap().usage.is_none());
        let c = external();
        assert!(c.take_if_current(page()).is_err());
        assert!(c.take_bound_if_current(page()).is_err());
    }

    #[test]
    fn generated_projection_preserves_order_and_rejects_detached_or_foreign_take() {
        use super::super::render::RenderGate;
        let mut frame = sample().frame;
        frame.literals.push(LocalPageLiteral {
            id: 8, group: 8, role: LocalPageRole::Label, text: "Next".into(),
        });
        let snapshot = frame.snapshot();
        let issue = || {
            let patch = live::lower(snapshot.clone()).unwrap()
                .compile(&snapshot, vec!["Hallo".into(), "Weiter".into()]).unwrap();
            Compiled::local(patch, 3, 4)
        };
        assert!(issue().bound_page(&frame).is_err());
        assert!(issue().bound().detached().is_err());
        let gate = RenderGate::new();
        let revision = gate.seal(issue().bound()).unwrap();
        let out = gate.take(revision, || true).unwrap().bound_page(&frame).unwrap();
        assert_eq!(out.literals[1].source_digest, blake3::hash(b"Next").as_bytes().to_vec());
        assert!(gate.take(revision, || true).is_err());
        frame.literals.swap(0, 1);
        assert!(issue().bound().bound_page(&frame).is_err());
    }

    #[test]
    fn exact_match_preserves_renderer_ids_and_is_single_use() {
        let c = candidate();
        let value = c.take_if_current(sample()).unwrap();
        assert_eq!(value.patches[0].id, 7);
        assert_eq!(value.patches[0].value, "Hallo");
        assert_eq!(value.output_tokens, 4);
        assert!(c.take_if_current(sample()).is_err());
    }

    #[test]
    fn stale_or_cross_surface_results_are_consumed() {
        let mut changed = sample();
        changed.frame.literals[0].text.push('!');
        let mut newer = sample();
        newer.frame.revision += 1;
        let mut page = sample();
        page.source = ContentSource::Page;
        for frame in [changed, newer, page] {
            let c = candidate();
            assert!(c.take_if_current(frame).is_err());
            assert!(c.take_if_current(sample()).is_err());
        }
    }

    #[test]
    fn invalid_identity_coverage_markup_and_revocation_fail_closed() {
        let mut invalid = sample();
        invalid.frame.literals[0].id = 0;
        assert!(Binding::capture(&invalid).is_err());
        let binding = Arc::new(Binding::capture(&sample()).unwrap());
        for values in [vec![], vec!["<script>".to_string()]] {
            assert!(
                binding
                    .passage_result(LocalTranslationCandidate {
                        values,
                        input_tokens: 0,
                        output_tokens: 0,
                    })
                    .is_err()
            );
        }
        let result = binding.passage_result(LocalTranslationCandidate {
            values: vec!["Hallo".into()], input_tokens: 3, output_tokens: 4,
        }).unwrap();
        let gate = binding.clone();
        let c = ContentCandidate::seal(binding.source, result, move || {
            !gate.cancelled.load(Ordering::Acquire)
        });
        binding.cancelled.store(true, Ordering::Release);
        assert!(c.take_if_current(sample()).is_err());
    }
}
