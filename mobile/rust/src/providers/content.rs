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
    ) -> Result<LocalPageCandidate, MobileError> {
        let patch = self
            .plan
            .compile(self.plan.snapshot(), value.values)
            .map_err(|_| internal("Invalid passage output"))?;
        Ok(LocalPageCandidate {
            patches: patch
                .literals
                .into_iter()
                .map(|lit| LocalPagePatch {
                    id: lit.slot.id,
                    group: lit.slot.group,
                    role: lit.slot.role.into(),
                    value: lit.value,
                })
                .collect(),
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
        })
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
            Route::Page(p) => p.execute_confirmed(fresh.frame)?,
        };
        Ok(Arc::new(ContentCandidate {
            _permit: Some(self.clone()),
            binding: self.binding.clone(),
            result: Mutex::new(Some(result)),
        }))
    }
}

#[derive(uniffi::Object)]
pub struct ContentCandidate {
    // Keep the session cancellation target alive until the candidate is released.
    _permit: Option<Arc<ContentPermit>>,
    binding: Arc<Binding>,
    result: Mutex<Option<LocalPageCandidate>>,
}

#[uniffi::export]
impl ContentCandidate {
    /// Consumes even on mismatch so reverting a stale document cannot replay
    /// a failed take. The host still fences its own write against later edits.
    pub fn take_if_current(&self, fresh: ContentFrame) -> Result<LocalPageCandidate, MobileError> {
        let result = self
            .result
            .lock()
            .map_err(|_| internal("Content lock unavailable"))?
            .take()
            .ok_or_else(|| internal("Content already consumed"))?;
        if !self.binding.current(&fresh) {
            return Err(internal("Stale content after execution"));
        }
        Ok(result)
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

    fn candidate() -> ContentCandidate {
        let binding = Arc::new(Binding::capture(&sample()).unwrap());
        let result = binding
            .passage_result(LocalTranslationCandidate {
                values: vec!["Hallo".into()],
                input_tokens: 3,
                output_tokens: 4,
            })
            .unwrap();
        ContentCandidate {
            _permit: None,
            binding,
            result: Mutex::new(Some(result)),
        }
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
        let c = candidate();
        for values in [vec![], vec!["<script>".to_string()]] {
            assert!(
                c.binding
                    .passage_result(LocalTranslationCandidate {
                        values,
                        input_tokens: 0,
                        output_tokens: 0,
                    })
                    .is_err()
            );
        }
        c.binding.cancelled.store(true, Ordering::Release);
        assert!(c.take_if_current(sample()).is_err());
    }
}
