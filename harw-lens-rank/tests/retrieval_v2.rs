//! Synthetic structural checks. The vectors are unit fixtures, not encoder results.
#[path = "../../experiments/harw-retrieval-head/evaluate_v2.rs"]
mod evaluation;

use evaluation::{Case, Citation, Judgment, Read, Signals, evaluate, fit_metric, fit_reranker};
use harw_lens_rank::adaptive::{E5_WIDTH, LexicalReranker, RESIDUAL_RANK, ResidualMetric};
use harw_lens_types::occurrence::{Occurrence, Revision, Scope};
use harw_lens_types::{ByteSpan, SourceRef};

const READ: Read = Read {
    owner: 7,
    vault: 11,
    scope: Scope {
        partition: 17,
        snapshot: 23,
    },
};

fn metric() -> Option<ResidualMetric> {
    let mut down = vec![0.0; E5_WIDTH * RESIDUAL_RANK];
    let mut up = down.clone();
    down[1] = 1.0;
    up[0] = 0.1;
    ResidualMetric::new(down, up, 0.1)
}

fn vector(x: f32) -> [f32; E5_WIDTH] {
    let mut v = [0.0; E5_WIDTH];
    v[0] = x;
    v[1] = (1.0 - x * x).sqrt();
    v
}

// The query requests a collection room and an issuer from the 2031 edition.
// A previous edition has the exact same room text, but is an invalid citation.
fn family(base: u128, item: &str) -> Option<Case> {
    let mut case = Case {
        read: READ,
        terms: vec![item.into(), "2031".into()],
        vector: vector(1.0),
        pool: Vec::new(),
        signals: Vec::new(),
    };
    let room = format!("{item} loft");
    let desk = format!("{item} keeper");
    for (doc, year, body, similarity, judgment) in [
        (0, 2030, room.as_str(), 0.90, Judgment::HardNegative),
        (0, 2031, room.as_str(), 0.86, Judgment::Relevant),
        (1, 2031, desk.as_str(), 0.72, Judgment::Relevant),
        (2, 2030, "repair log", 0.60, Judgment::Other),
    ] {
        let prefix = "🧭 cafe\u{301}\r\n";
        let projection = format!("{prefix}{body} — fin");
        let revision = Revision {
            scope: READ.scope,
            source: base + doc,
            revision: year,
        };
        let source = SourceRef::Artifact {
            id: format!("station-{}/{year}", revision.source),
        };
        let span = ByteSpan {
            start: prefix.len(),
            end: prefix.len() + body.len(),
        };
        let row = Occurrence::from_span(revision, &source, &projection, span)?;
        let mut terms: Vec<_> = body.split_whitespace().map(String::from).collect();
        terms.extend(["station".into(), revision.source.to_string(), year.to_string()]);
        let text_match = if doc == 2 { 0.0 } else { 0.5 };
        case.signals.push(Signals {
            citation: Citation {
                read: READ,
                id: row.id(),
            },
            terms,
            vector: vector(similarity),
            // Two query words, one match per channel. Fixtures use four-letter
            // items, so matching the item covers half the query trigrams.
            coverage: [text_match, if year == 2031 { 0.5 } else { 0.0 }, text_match],
            judgment,
        });
        case.pool.push(row);
    }
    Some(case)
}

type Check = Result<(), &'static str>;

#[test]
fn train_and_evaluate_disjoint_families() -> Check {
    let train = [
        family(10, "kite").ok_or("wind")?,
        family(20, "tile").ok_or("mosaic")?,
    ];
    let metric = fit_metric(&train, 0.1).ok_or("metric")?;
    let learned = metric.transform(&train[0].vector).ok_or("projection")?;
    assert!(learned[1] > 0.0);
    assert!(fit_metric(&[], 0.1).is_none());
    let rr = fit_reranker(&train, &metric).ok_or("training pair")?;
    let mut held = family(30, "bell").ok_or("chimes")?;
    // Different held-out margins and input order, same two required roles.
    for (row, x) in held.signals.iter_mut().zip([0.83, 0.79, 0.71, 0.14]) {
        row.vector = vector(x);
    }
    held.pool.swap(2, 3);
    held.signals.swap(2, 3);
    let r = evaluate(&held, &metric, &rr).ok_or("ranking")?;
    let ids = [0, 1, 3, 2].map(|i| held.signals[i].citation);
    assert_eq!(held.pool[0].chunk().text, held.pool[1].chunk().text);
    assert_eq!(ids[0].id.start, "🧭 cafe\u{301}\r\n".len());
    assert_eq!(ids[0].id.end, ids[1].id.end);
    assert_ne!(ids[0].id.revision, ids[1].id.revision);
    assert_eq!(r.lexical.order, [ids[1], ids[2], ids[0]]);
    assert_eq!(r.frozen.order, ids);
    assert_eq!(r.hybrid.order, [ids[1], ids[0], ids[2], ids[3]]);
    assert!(r.residual.hard_negative_first);
    assert_eq!(r.residual.reciprocal_rank, 0.5);
    assert_eq!(r.reranked.order[0], ids[1]);
    assert_eq!(r.reranked.order[3..], r.residual.order[3..]);
    assert_eq!(r.reranked.recall_at_3, 1.0);
    assert!(r.reranked.ndcg_at_3 > r.residual.ndcg_at_3);
    Ok(())
}

#[test]
fn empty_lexical_lane_and_missed_positive_are_not_filled_in() -> Check {
    let mut case = family(40, "loom").ok_or("weaving")?;
    case.terms = vec!["absent".into()];
    for row in &mut case.signals {
        row.coverage = [0.0; 3];
        row.judgment = Judgment::HardNegative;
    }
    case.signals[3].judgment = Judgment::Relevant;
    let metric = metric().ok_or("metric")?;
    let rr = LexicalReranker::new([0.1; 3], 1.0).ok_or("head")?;
    let r = evaluate(&case, &metric, &rr).ok_or("ranking")?;
    assert!(r.lexical.order.is_empty());
    assert_eq!(r.lexical.reciprocal_rank, 0.0);
    assert_eq!(r.hybrid.order, r.frozen.order);
    assert_eq!(r.reranked.recall_at_3, 0.0);
    assert_eq!(r.reranked.reciprocal_rank, 0.25);
    assert!(fit_reranker(&[case], &metric).is_none());
    Ok(())
}

#[test]
fn reject_unbound_signals_and_invalid_projection() -> Check {
    let mut case = family(50, "lamp").ok_or("lighting")?;
    let metric = metric().ok_or("metric")?;
    let rr = LexicalReranker::new([0.0; 3], 0.0).ok_or("head")?;
    let rejected = |c: &Case| evaluate(c, &metric, &rr).is_none();
    // Even an encoder collision cannot merge citations from different issues.
    case.signals[1].vector = case.signals[0].vector;
    let tied = evaluate(&case, &metric, &rr).ok_or("tie")?;
    assert_eq!(tied.frozen.order.len(), 4);
    assert_eq!(tied.frozen.order[0].id.revision, 2030);
    assert_eq!(tied.frozen.order[1].id.revision, 2031);
    case.signals[0].citation.read.owner += 1;
    assert!(rejected(&case));
    case.signals[0].citation.read = READ;
    case.signals[0].citation.read.vault += 1;
    assert!(rejected(&case));
    case.signals[0].citation.read = READ;
    case.read.scope.snapshot += 1;
    for s in &mut case.signals {
        s.citation.read = case.read;
    }
    assert!(rejected(&case));
    case.read = READ;
    for s in &mut case.signals {
        s.citation.read = READ;
    }
    case.signals.swap(0, 1);
    assert!(rejected(&case));
    case.signals.swap(0, 1);
    case.signals[3].vector[0] = f32::NAN;
    assert!(rejected(&case));
    case.signals[3].vector = vector(0.60);
    let item = &case.pool[0];
    let source = &item.chunk().source;
    let rev = item.revision();
    assert!(Occurrence::from_span(rev, source, "💡", ByteSpan { start: 1, end: 4 }).is_none());
    let text = format!("🧭 cafe\u{301}\r\n{}", item.chunk().text);
    let duplicate = Occurrence::from_span(rev, source, &text, item.chunk().span).ok_or("copy")?;
    case.signals[1].citation.id = duplicate.id();
    case.pool[1] = duplicate;
    assert!(rejected(&case));
    Ok(())
}
