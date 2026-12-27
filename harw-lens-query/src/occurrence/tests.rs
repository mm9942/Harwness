//! Synthetic regressions for the opt-in occurrence path only.
use super::{Owner, Projection, query_occurrences};
use crate::test_support::{TestError, TestResult};
use crate::{IndexSelector, ReadScope};
use harw_lens_rank::occurrence::rrf_fuse_occurrences;
use harw_lens_types::occurrence::{Occurrence, Revision, Scope};
use harw_lens_types::{ByteSpan, SourceRef};
use std::cell::{Cell, RefCell};

const VIEW: Scope = Scope {
    partition: 7,
    snapshot: 9,
};

fn rev(source: u128, revision: u128) -> Revision {
    Revision {
        scope: VIEW,
        source,
        revision,
    }
}

fn origin(source: u128) -> SourceRef {
    SourceRef::Artifact {
        id: source.to_string(),
    }
}

fn row(r: Revision, start: usize) -> TestResult<Occurrence> {
    Occurrence::from_span(
        r,
        &origin(r.source),
        "Café Café",
        ByteSpan {
            start,
            end: start + 5,
        },
    )
    .ok_or(TestError::Missing("valid synthetic occurrence"))
}

#[test]
fn identical_bytes_keep_revisions_sources_and_spans_in_both_orders() -> TestResult {
    let pool = [
        row(rev(10, 1), 0)?,
        row(rev(10, 2), 0)?,
        row(rev(11, 1), 0)?,
        row(rev(10, 1), 6)?,
    ];
    let [a, b, c, d] = &pool;
    assert!(pool.iter().all(|r| r.chunk().digest == a.chunk().digest));
    let run = |lanes: &[Vec<&Occurrence>]| {
        rrf_fuse_occurrences(VIEW, &pool, lanes).map(|hits| {
            hits.into_iter()
                .map(|(r, score)| (r.id(), r.chunk().source.clone(), score))
                .collect::<Vec<_>>()
        })
    };
    let revisions = Some(vec![
        (a.id(), origin(10), 1.0_f32 / 61.0),
        (b.id(), origin(10), 1.0_f32 / 61.0),
    ]);
    assert_eq!(run(&[vec![a], vec![b]]), revisions);
    assert_eq!(run(&[vec![b], vec![a]]), revisions);
    let repeated = Some(vec![
        (a.id(), origin(10), 2.0_f32 / 61.0),
        (c.id(), origin(11), 1.0_f32 / 62.0),
        (d.id(), origin(10), 1.0_f32 / 63.0),
    ]);
    assert_eq!(run(&[vec![a, a, c, d], vec![a]]), repeated);
    assert_eq!(run(&[vec![a], vec![a, a, c, d]]), repeated);
    assert_eq!((d.id().start, d.id().end), (6, 11));
    Ok(())
}

#[test]
fn foreign_votes_and_mixed_pools_fail_closed() -> TestResult {
    let r = rev(10, 1);
    for scope in [
        VIEW,
        Scope { partition: 8, ..VIEW },
        Scope { snapshot: 10, ..VIEW },
    ] {
        let pool = [row(r, 0)?, row(Revision { scope, ..r }, 0)?];
        let lanes = [vec![&pool[0]], vec![&pool[1]]];
        assert!(rrf_fuse_occurrences(VIEW, &pool[..1], &lanes).is_none());
        assert!(rrf_fuse_occurrences(VIEW, &pool, &lanes).is_none());
        if scope != VIEW {
            let different = Revision { scope, ..rev(11, 1) };
            let mixed = [row(r, 0)?, row(different, 0)?];
            assert!(rrf_fuse_occurrences(VIEW, &mixed, &[]).is_none());
        }
    }
    let split = ByteSpan { start: 0, end: 4 };
    assert!(Occurrence::from_span(r, &origin(10), "Café", split).is_none());
    Ok(())
}

#[derive(Default)]
struct Fixture {
    loaded: RefCell<Vec<Revision>>,
    revoked: Cell<bool>,
    revoke_at_rank: bool,
}

impl Owner for Fixture {
    fn current(&self, scope: Scope, s: &IndexSelector, q: &str) -> bool {
        scope == VIEW && s.index_name == "docs" && q == "Café" && !self.revoked.get()
    }

    fn eligible(&self, r: Revision) -> Option<bool> {
        Some(r.scope == VIEW && r.source == 10)
    }

    fn load(&self, r: Revision) -> Option<Projection> {
        self.loaded.borrow_mut().push(r);
        Some(Projection {
            revision: r,
            source: origin(r.source),
            text: "Café".to_string(),
            spans: vec![ByteSpan { start: 0, end: 5 }],
        })
    }

    fn extra_lanes<'a>(&self, pool: &'a [Occurrence]) -> Option<Vec<Vec<&'a Occurrence>>> {
        assert_eq!(pool.len(), 2);
        self.revoked.set(self.revoke_at_rank);
        Some(vec![vec![&pool[1], &pool[1]]])
    }
}

#[test]
fn preflight_precedes_load_and_revocation_discards_results() {
    let host = Fixture::default();
    let selector = IndexSelector::new("docs", "workspace");
    let allowed = ReadScope::single("workspace");
    let run = |owner: &Fixture, read: &ReadScope, metadata: &[Revision]| {
        query_occurrences(owner, &selector, read, VIEW, metadata, "Café")
    };
    let docs = [rev(10, 2), rev(99, 1), rev(10, 1)];
    let mut mixed = docs;
    mixed[2].scope.snapshot += 1;
    assert!(run(&host, &allowed, &mixed).is_none());
    assert!(run(&host, &ReadScope::default(), &docs).is_none());
    assert!(host.loaded.borrow().is_empty());
    let hits = run(&host, &allowed, &docs);
    assert_eq!(*host.loaded.borrow(), vec![rev(10, 1), rev(10, 2)]);
    assert_eq!(hits, run(&Fixture::default(), &allowed, &[docs[2], docs[0]]));
    assert!(hits.is_some_and(|h| {
        h.len() == 2 && h[0].0.revision == 2 && h[1].0.revision == 1
            && h[0].1.score == 1.0_f32 / 62.0 + 1.0_f32 / 61.0
    }));
    let stale = Fixture {
        revoke_at_rank: true,
        ..Fixture::default()
    };
    assert!(run(&stale, &allowed, &docs).is_none());
}
