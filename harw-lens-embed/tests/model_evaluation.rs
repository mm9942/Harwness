//! Synthetic, offline evaluation seam for local Lens adapters.
//! No I/O, credentials, production source records, or permission grants.
#![forbid(unsafe_code)]

#[path = "model_evaluation/dense.rs"]
pub mod dense;
#[path = "model_evaluation/fixtures.rs"]
mod fixtures;
#[path = "model_evaluation/metrics.rs"]
pub mod metrics;
#[cfg(test)]
#[path = "model_evaluation/contracts.rs"]
mod contracts;

use metrics::Summary;
use std::collections::BTreeMap;
use std::time::Duration;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Family { Workbench, Task, Memory, Ready, Browser }
impl Family {
    const ALL: [Self; 5] = [Self::Workbench, Self::Task, Self::Memory, Self::Ready, Self::Browser];
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Language { English, German, Japanese }
impl Language {
    const ALL: [Self; 3] = [Self::English, Self::German, Self::Japanese];
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Split { Development, Check }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error { BadProfile, BadFixture, TokenBudget, Backend, BadVector, InvalidRanking, Stale }

#[derive(Clone)]
pub struct Document { pub id: u16, pub text: String }

struct Case {
    family: Family,
    query_language: Language,
    document_language: Language,
    documents: Vec<Document>,
    question: String,
    gold: Vec<(u16, u8)>,
}

pub struct Hit { pub id: u16, pub score: f64 }

pub struct Request<'a> {
    pub family: Family,
    pub query_language: Language,
    pub document_language: Language,
    pub documents: &'a [Document],
    pub question: &'a str,
    ticket: Arc<()>,
}

pub struct Reply {
    ticket: Arc<()>,
    hits: Vec<Hit>,
    elapsed: Duration,
}

impl Request<'_> {
    pub fn reply(&self, hits: Vec<Hit>, elapsed: Duration) -> Reply {
        Reply { ticket: Arc::clone(&self.ticket), hits, elapsed }
    }
}

pub type Slice = (Family, Language, Language);

pub struct Report {
    pub split: Split,
    pub overall: Summary,
    pub slices: BTreeMap<Slice, Summary>,
    pub p50: Duration,
    pub p95: Duration,
}

/// Synchronous adapter seam. One reply per request, highest score first, ID ascending on ties.
/// The guard tests cancellation and simulated revocation. It confers no authority.
pub fn evaluate(
    split: Split,
    current: &dyn Fn() -> bool,
    mut rank: impl FnMut(Request<'_>) -> Result<Reply, Error>,
) -> Result<Report, Error> {
    let mut overall = Summary::default();
    let mut slices = BTreeMap::<Slice, Summary>::new();
    let mut durations = Vec::with_capacity(180);
    if !current() { return Err(Error::Stale); }
    for case in fixtures::cases(split) {
        if !current() { return Err(Error::Stale); }
        let ticket = Arc::new(());
        let reply = rank(Request {
            family: case.family, query_language: case.query_language,
            document_language: case.document_language, documents: &case.documents,
            question: &case.question, ticket: Arc::clone(&ticket),
        })?;
        if !current() || !Arc::ptr_eq(&reply.ticket, &ticket) { return Err(Error::Stale); }
        let quality = metrics::score(&case.documents, &case.gold, &reply.hits)?;
        let returned = !reply.hits.is_empty();
        let key = (case.family, case.query_language, case.document_language);
        slices.entry(key).or_default().push(quality, returned);
        overall.push(quality, returned);
        durations.push(reply.elapsed);
    }
    if durations.len() != 180 || slices.len() != 45
        || slices.values().any(|s| s.answerable != 3 || s.no_answer != 1)
    {
        return Err(Error::BadFixture);
    }
    durations.sort_unstable();
    let percentile = |p: usize| durations[(durations.len() * p).div_ceil(100) - 1];
    if !current() { return Err(Error::Stale); }
    Ok(Report { split, overall, slices, p50: percentile(50), p95: percentile(95) })
}
