use super::*;
use dense::{LocalProfile, Model, dense_trial};
use harw_lens_embed::{EmbedError, Embedder};
use harw_lens_types::Locality;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn language_partitions_and_query_counts() -> Result<(), Error> {
    for split in [Split::Development, Split::Check] {
        let mut seen = BTreeMap::new();
        let mut calls = 0;
        let report = evaluate(split, &|| true, |request| {
            assert_eq!(request.documents.len(), 40);
            for doc in request.documents {
                let key = (request.family, request.document_language, doc.text.clone());
                if let Some(old) = seen.insert(doc.id, key.clone()) { assert_eq!(old, key); }
            }
            calls += 1;
            Ok(request.reply(Vec::new(), Duration::from_millis(calls)))
        })?;
        assert_eq!((calls, seen.len()), (180, 600));
        assert_eq!(report.overall.answerable, 135);
        assert_eq!(report.overall.no_answer, 45);
        assert_eq!(report.overall.false_positives, 0);
        assert_eq!((report.p50.as_millis(), report.p95.as_millis()), (90, 171));
    }
    Ok(())
}

#[test]
fn revocation_and_replay_discard_the_run() {
    let live = Cell::new(true);
    let mut saved = None;
    let first = evaluate(Split::Check, &|| live.get(), |request| {
        saved = Some(request.reply(Vec::new(), Duration::ZERO));
        live.set(false);
        Ok(request.reply(Vec::new(), Duration::ZERO))
    });
    assert!(matches!(first, Err(Error::Stale)));
    let replay = evaluate(Split::Check, &|| true, |_| saved.take().ok_or(Error::Backend));
    assert!(matches!(replay, Err(Error::Stale)));
    let denied = evaluate(Split::Check, &|| false, |_| Err(Error::Backend));
    assert!(matches!(denied, Err(Error::Stale)));
}

#[test]
fn malformed_or_forbidden_hits_below_cutoff_are_rejected() {
    let documents: Vec<_> = (0..40).map(|id| Document { id, text: String::new() }).collect();
    for invalid in [
        Hit { id: 601, score: -21.0 }, Hit { id: 0, score: -21.0 },
        Hit { id: 20, score: f64::NAN }, Hit { id: 20, score: 1.0 },
    ] {
        let mut hits: Vec<_> = (0..20).map(|id| Hit { id, score: -f64::from(id) }).collect();
        hits.push(invalid);
        assert_eq!(metrics::score(&documents, &[], &hits), Err(Error::InvalidRanking));
    }
    let ties = [Hit { id: 7, score: 0.0 }, Hit { id: 3, score: 0.0 }];
    assert_eq!(metrics::score(&documents, &[(3, 1)], &ties), Err(Error::InvalidRanking));
}

#[derive(Clone, Copy)]
enum Behavior { Valid, Short, Extra, Zero, NonFinite, Remote }

struct Mock {
    behavior: Behavior,
    calls: AtomicUsize,
}

impl Mock {
    fn new(behavior: Behavior) -> Self {
        Self { behavior, calls: AtomicUsize::new(0) }
    }
}

impl Embedder for Mock {
    fn dimensions(&self) -> usize { 384 }

    fn locality(&self) -> Locality {
        if matches!(self.behavior, Behavior::Remote) { Locality::Remote } else { Locality::Local }
    }

    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert!(texts.len() <= 8);
        assert!(texts.iter().all(|s| s.starts_with("passage: [") || s.starts_with("query: [")));
        let mut row = vec![0.0; 384];
        row[0] = 3.0;
        let mut count = texts.len();
        match self.behavior {
            Behavior::Short => { row.pop(); }
            Behavior::Extra => count += 1,
            Behavior::Zero => row[0] = 0.0,
            Behavior::NonFinite => row[383] = f32::INFINITY,
            Behavior::Valid | Behavior::Remote => {}
        }
        Ok(vec![row; count])
    }
}

fn profile(encoder: &Mock) -> LocalProfile<'_> {
    LocalProfile {
        model: Model::E5Small, artifact_digest: [1; 32],
        output_width: 384, max_tokens: 512, batch_size: 8, threshold: 0.99,
        encoder, token_count: &|_| Ok(12),
    }
}

#[test]
fn local_reference_path_counts_vectors_and_batches() -> Result<(), Error> {
    let mock = Mock::new(Behavior::Valid);
    let report = dense_trial(&profile(&mock), Split::Development, &|| true)?;
    assert_eq!(report.raw_vector_bytes, 600 * 384 * 4);
    assert_eq!(mock.calls.load(Ordering::Relaxed), 15 * 5 + 180);
    assert_eq!(report.report.overall.false_positives, 45);
    Ok(())
}

#[test]
fn reject_invalid_vectors_and_do_not_invoke_denied_backends() {
    for mode in [Behavior::Short, Behavior::Extra, Behavior::Zero, Behavior::NonFinite] {
        let mock = Mock::new(mode);
        assert!(matches!(dense_trial(&profile(&mock), Split::Check, &|| true), Err(Error::BadVector)));
    }
    let remote = Mock::new(Behavior::Remote);
    assert!(matches!(dense_trial(&profile(&remote), Split::Check, &|| true), Err(Error::BadProfile)));
    assert_eq!(remote.calls.load(Ordering::Relaxed), 0);
    let local = Mock::new(Behavior::Valid);
    let mut blocked = profile(&local);
    blocked.max_tokens = 11;
    assert!(matches!(dense_trial(&blocked, Split::Check, &|| true), Err(Error::TokenBudget)));
    blocked.output_width = 128;
    assert!(matches!(blocked.recipe_id(), Err(Error::BadProfile)));
    assert_eq!(local.calls.load(Ordering::Relaxed), 0);
}

#[test]
fn same_width_never_implies_same_recipe() -> Result<(), Error> {
    let mock = Mock::new(Behavior::Valid);
    let mut binding = profile(&mock);
    let e5 = binding.recipe_id()?;
    binding.model = Model::Granite107;
    let granite = binding.recipe_id()?;
    assert_ne!(e5, granite);
    binding.artifact_digest = [2; 32];
    assert_ne!(granite, binding.recipe_id()?);
    Ok(())
}
