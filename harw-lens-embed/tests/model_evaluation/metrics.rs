//! All ranks are one-based. Empty gold has its own abstention metric.
use super::{Document, Error, Hit};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quality {
    pub recall: [f64; 3],
    pub ndcg10: f64,
    pub rr10: f64,
}

fn gain(grade: u8, rank: usize) -> f64 {
    f64::from((1u8 << grade) - 1) / ((rank + 1) as f64).log2()
}

pub(super) fn score(docs: &[Document], gold: &[(u16, u8)], hits: &[Hit])
    -> Result<Option<Quality>, Error>
{
    let allowed: BTreeSet<_> = docs.iter().map(|d| d.id).collect();
    let mut ids = BTreeSet::new();
    if allowed.len() != docs.len() || gold.iter().any(|&(id, grade)| {
        !allowed.contains(&id) || !(1..=3).contains(&grade) || !ids.insert(id)
    }) {
        return Err(Error::BadFixture);
    }
    ids.clear();
    if hits.len() > docs.len() || hits.iter().any(|h| {
        !allowed.contains(&h.id) || !ids.insert(h.id) || !h.score.is_finite()
    }) || hits.windows(2).any(|p| {
        p[0].score < p[1].score || (p[0].score == p[1].score && p[0].id > p[1].id)
    }) {
        return Err(Error::InvalidRanking);
    }
    if gold.is_empty() { return Ok(None); }
    let mut grades: Vec<_> = gold.iter().map(|&(_, grade)| grade).collect();
    grades.sort_unstable_by(|a, b| b.cmp(a));
    let ideal: f64 = grades.iter().take(10).enumerate()
        .map(|(i, &g)| gain(g, i + 1)).sum();
    let mut quality = Quality::default();
    for (i, hit) in hits.iter().take(20).enumerate() {
        let Some(&(_, grade)) = gold.iter().find(|&&(id, _)| id == hit.id) else { continue };
        let rank = i + 1;
        for (total, cutoff) in quality.recall.iter_mut().zip([5, 10, 20]) {
            if rank <= cutoff { *total += 1.0 / gold.len() as f64; }
        }
        if rank <= 10 {
            quality.ndcg10 += gain(grade, rank) / ideal;
            if quality.rr10 == 0.0 { quality.rr10 = 1.0 / rank as f64; }
        }
    }
    Ok(Some(quality))
}

#[derive(Default, Debug)]
pub struct Summary {
    pub answerable: usize,
    pub no_answer: usize,
    pub false_positives: usize,
    pub mean: Quality,
}

impl Summary {
    pub(super) fn push(&mut self, quality: Option<Quality>, returned: bool) {
        let Some(q) = quality else {
            self.no_answer += 1;
            self.false_positives += usize::from(returned);
            return;
        };
        self.answerable += 1;
        let n = self.answerable as f64;
        for (mean, value) in self.mean.recall.iter_mut().zip(q.recall) {
            *mean += (value - *mean) / n;
        }
        self.mean.ndcg10 += (q.ndcg10 - self.mean.ndcg10) / n;
        self.mean.rr10 += (q.rr10 - self.mean.rr10) / n;
    }
}

#[test]
fn graded_cutoffs_and_abstention() -> Result<(), Error> {
    let docs: Vec<_> = (1..=21).map(|id| Document { id, text: String::new() }).collect();
    let hits: Vec<_> = (1..=21).map(|id| Hit { id, score: -f64::from(id) }).collect();
    let a = score(&docs, &[(5, 1), (10, 3), (20, 2), (21, 1)], &hits)?.ok_or(Error::BadFixture)?;
    let ideal = 7.0 + 3.0 / 3_f64.log2() + 0.5 + 1.0 / 5_f64.log2();
    assert_eq!(a.recall, [0.25, 0.5, 0.75]);
    assert!((a.ndcg10 - (1.0 / 6_f64.log2() + 7.0 / 11_f64.log2()) / ideal).abs() < 1e-12);
    assert_eq!(a.rr10, 0.2);
    let mut summary = Summary::default();
    summary.push(Some(a), true);
    for grade in [vec![(11, 1)], vec![(10, 1)], vec![]] {
        summary.push(score(&docs, &grade, &hits)?, true);
    }
    assert_eq!((summary.answerable, summary.no_answer, summary.false_positives), (3, 1, 1));
    assert!((summary.mean.recall[0] - 1.0 / 12.0).abs() < 1e-12);
    assert!((summary.mean.rr10 - 0.1).abs() < 1e-12);
    Ok(())
}
