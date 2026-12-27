//! Synthetic-only, synchronous Rust seam. No model loading, network or job client.
#![forbid(unsafe_code)]

pub mod config;
pub mod profiles;

use config::{EMBED_LIMIT, FROZEN_K, MAX_PARTITION, PAIR_INSTRUCTION, PAIR_LIMIT};
use profiles::{Encoder, Model, QWEN_RERANK};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Disabled, Stale, Profile, TokenLimit, InvalidInput, InvalidVector, InvalidScore, Backend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode { SyntheticLocal, RealLocal, Remote }

/// The owner binds a verified immutable artifact set, including tokenizer,
/// engine revision, precision, pooling and template. A digest is not authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub source: Model,
    pub artifact_set: [u8; 32],
    pub mode: Mode,
}

#[derive(Clone, Copy)]
pub enum Input<'a> {
    /// Already prefixed. The backend owns tokenization, special tokens and pooling.
    Text { profile: Encoder, prepared: &'a str },
    /// The backend owns the pinned model card's full yes/no pair template.
    Pair { instruction: &'static str, query: &'a str, passage: &'a str },
}

pub trait LocalBackend {
    fn binding(&self) -> Binding;
    /// Count the complete rendered input, special tokens included. Never truncate.
    fn tokens(&self, input: Input<'_>) -> Result<usize, Error>;
}

pub trait LocalEncoder: LocalBackend {
    /// One untruncated pooled vector for the same input counted by tokens().
    fn pooled(&self, profile: Encoder, prepared: &str) -> Result<Vec<f32>, Error>;
}

pub trait LocalReranker: LocalBackend {
    /// Last-position pre-softmax logits in the named order, not token probabilities.
    fn pair_logits(&self, instruction: &str, query: &str, passage: &str)
        -> Result<Logits, Error>;
}

pub struct Logits { pub yes: f64, pub no: f64 }

#[derive(Clone, Copy)]
pub struct Document<'a> { pub id: u16, pub text: &'a str }

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit { pub id: u16, pub score: f64 }

pub struct Gate<'a> {
    pub expected: Binding,
    /// Check the original scope, snapshot, grant and epoch, including at publication.
    pub current: &'a dyn Fn() -> bool,
}

impl Gate<'_> {
    fn check(&self, backend: &dyn LocalBackend, source: Model) -> Result<(), Error> {
        if !(self.current)() { return Err(Error::Stale); }
        let actual = backend.binding();
        if actual.mode != Mode::SyntheticLocal || self.expected.mode != Mode::SyntheticLocal {
            return Err(Error::Disabled);
        }
        if actual != self.expected || actual.source != source || actual.artifact_set == [0; 32] {
            return Err(Error::Profile);
        }
        Ok(())
    }

    fn admit(&self, backend: &dyn LocalBackend, source: Model, input: Input<'_>, max: usize)
        -> Result<(), Error>
    {
        self.check(backend, source)?;
        if !(1..=max).contains(&backend.tokens(input)?) { return Err(Error::TokenLimit); }
        self.check(backend, source)
    }
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 64 * 1024 && !text.contains('\0')
}

fn partition(query: &str, docs: &[Document<'_>]) -> Result<BTreeSet<u16>, Error> {
    let mut ids = BTreeSet::new();
    if !valid_text(query) || !(1..=MAX_PARTITION).contains(&docs.len())
        || docs.iter().any(|d| !valid_text(d.text) || !ids.insert(d.id))
    {
        return Err(Error::InvalidInput);
    }
    Ok(ids)
}

fn embed(
    gate: &Gate<'_>, backend: &dyn LocalEncoder, profile: Encoder, prepared: String,
) -> Result<Vec<f32>, Error> {
    let input = Input::Text { profile, prepared: &prepared };
    gate.admit(backend, profile.source(), input, EMBED_LIMIT)?;
    let mut row = backend.pooled(profile, &prepared)?;
    gate.check(backend, profile.source())?;
    if row.len() != profile.full_width() || row.iter().any(|x| !x.is_finite()) {
        return Err(Error::InvalidVector);
    }
    row.truncate(profile.width());
    let norm = row.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
    if !norm.is_finite() || norm == 0.0 { return Err(Error::InvalidVector); }
    for x in &mut row { *x = (f64::from(*x) / norm) as f32; }
    Ok(row)
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        if a.score == b.score { a.id.cmp(&b.id) } else { b.score.total_cmp(&a.score) }
    });
}

/// Exhaustive, stateless reference for one small approved partition only.
/// Use Lens for durable retrieval. Its existing descriptor path already prefixes.
pub fn shortlist(
    gate: &Gate<'_>, backend: &dyn LocalEncoder, profile: Encoder,
    query: &str, docs: &[Document<'_>],
) -> Result<Vec<Hit>, Error> {
    gate.check(backend, profile.source())?;
    partition(query, docs)?;
    let q = embed(gate, backend, profile, format!("{}{query}", profile.query_prefix()))?;
    let mut hits = Vec::with_capacity(docs.len());
    for doc in docs {
        let text = format!("{}{}", profile.passage_prefix(), doc.text);
        let v = embed(gate, backend, profile, text)?;
        let score = v.iter().zip(&q).map(|(&x, &y)| f64::from(x) * f64::from(y)).sum::<f64>();
        if !score.is_finite() { return Err(Error::InvalidScore); }
        hits.push(Hit { id: doc.id, score: score.clamp(-1.0, 1.0) });
    }
    sort_hits(&mut hits);
    hits.truncate(FROZEN_K);
    gate.check(backend, profile.source())?;
    Ok(hits)
}

/// Rerank exactly the supplied baseline candidates. Never invoke for new IDs.
/// The owner keeps the candidate list bound to the authorized snapshot and query.
pub fn rerank(
    gate: &Gate<'_>, backend: &dyn LocalReranker, query: &str, docs: &[Document<'_>],
    frozen: &[Hit],
) -> Result<Vec<Hit>, Error> {
    gate.check(backend, QWEN_RERANK)?;
    let mut allowed = partition(query, docs)?;
    if frozen.len() > FROZEN_K
        || frozen.iter().any(|h| !h.score.is_finite() || !allowed.remove(&h.id))
        || frozen.windows(2).any(|p| p[0].score < p[1].score
            || (p[0].score == p[1].score && p[0].id > p[1].id))
    {
        return Err(Error::InvalidInput);
    }
    let mut hits = Vec::with_capacity(frozen.len());
    for hit in frozen {
        let doc = docs.iter().find(|d| d.id == hit.id).ok_or(Error::InvalidInput)?;
        let input = Input::Pair { instruction: PAIR_INSTRUCTION, query, passage: doc.text };
        gate.admit(backend, QWEN_RERANK, input, PAIR_LIMIT)?;
        let Logits { yes, no } = backend.pair_logits(PAIR_INSTRUCTION, query, doc.text)?;
        gate.check(backend, QWEN_RERANK)?;
        if !yes.is_finite() || !no.is_finite() { return Err(Error::InvalidScore); }
        let z = (-(yes - no).abs()).exp();
        let score = if yes >= no { 1.0 / (1.0 + z) } else { z / (1.0 + z) };
        hits.push(Hit { id: hit.id, score });
    }
    sort_hits(&mut hits);
    gate.check(backend, QWEN_RERANK)?;
    Ok(hits)
}
