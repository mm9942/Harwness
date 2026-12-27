//! Offline local adapter. No model discovery, HTTP, persistent index, or scheduler.
use super::{Error, Hit, Report, Split, evaluate};
use harw_lens_embed::{Embedder, EmbeddingDescriptor, prepare_document, prepare_query};
use harw_lens_types::Locality;
use std::mem::size_of;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Model { E5Small, Granite107, Qwen06, Qwen4, Qwen8, BgeM3 }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pooling { MaskedMean, Cls, LastNonPadding }

impl Model {
    pub fn specification(self) -> (&'static str, usize, usize, Pooling) {
        use Model::*;
        match self {
            E5Small => ("intfloat/multilingual-e5-small", 384, 512, Pooling::MaskedMean),
            Granite107 => ("ibm-granite/granite-embedding-107m-multilingual", 384, 512, Pooling::Cls),
            Qwen06 => ("Qwen/Qwen3-Embedding-0.6B", 1024, 32768, Pooling::LastNonPadding),
            Qwen4 => ("Qwen/Qwen3-Embedding-4B", 2560, 32768, Pooling::LastNonPadding),
            Qwen8 => ("Qwen/Qwen3-Embedding-8B", 4096, 32768, Pooling::LastNonPadding),
            BgeM3 => ("BAAI/bge-m3", 1024, 8192, Pooling::Cls),
        }
    }

    fn descriptor(self) -> EmbeddingDescriptor {
        let (document, query) = match self {
            Self::E5Small => ("passage: ", "query: "),
            Self::Qwen06 | Self::Qwen4 | Self::Qwen8 =>
                ("", "Instruct: Retrieve the relevant passage for the given query.\nQuery:"),
            Self::Granite107 | Self::BgeM3 => ("", ""),
        };
        EmbeddingDescriptor {
            document_prefix: document.into(), query_prefix: query.into(), normalize: true,
        }
    }
}

/// Supplied by the trusted local owner. Digest covers verified weights, tokenizer,
/// precision, graph/runtime, pooling and special-token policy. Never take it from a query.
pub struct LocalProfile<'a> {
    pub model: Model,
    pub artifact_digest: [u8; 32],
    pub output_width: usize,
    pub max_tokens: usize,
    pub batch_size: usize,
    pub threshold: f64,
    pub encoder: &'a dyn Embedder,
    pub token_count: &'a dyn Fn(&str) -> Result<usize, Error>,
}

impl LocalProfile<'_> {
    fn validate(&self) -> Result<(), Error> {
        let (_, full, max, pooling) = self.model.specification();
        let lower = if pooling == Pooling::LastNonPadding { 32 } else { full };
        if self.encoder.locality() != Locality::Local || self.encoder.dimensions() != full
            || self.artifact_digest == [0; 32] || !(lower..=full).contains(&self.output_width)
            || !(1..=max).contains(&self.max_tokens) || !(1..=40).contains(&self.batch_size)
            || !(-1.0..=1.0).contains(&self.threshold)
        {
            return Err(Error::BadProfile);
        }
        Ok(())
    }

    fn encode(&self, texts: &[String], current: &dyn Fn() -> bool) -> Result<Vec<Vec<f32>>, Error> {
        for text in texts {
            if !(1..=self.max_tokens).contains(&(self.token_count)(text)?) {
                return Err(Error::TokenBudget);
            }
        }
        let mut output = Vec::with_capacity(texts.len());
        let (_, full, _, _) = self.model.specification();
        for batch in texts.chunks(self.batch_size) {
            if !current() { return Err(Error::Stale); }
            let rows = self.encoder.embed(batch).map_err(|_| Error::Backend)?;
            if !current() { return Err(Error::Stale); }
            if rows.len() != batch.len() { return Err(Error::BadVector); }
            for mut row in rows {
                if row.len() != full || row.iter().any(|x| !x.is_finite()) {
                    return Err(Error::BadVector);
                }
                row.truncate(self.output_width);
                let norm = row.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
                if norm == 0.0 || !norm.is_finite() { return Err(Error::BadVector); }
                for x in &mut row { *x = (f64::from(*x) / norm) as f32; }
                output.push(row);
            }
        }
        Ok(output)
    }

    /// The caller attests the backend identity. Lens does not expose a weights digest.
    pub fn recipe_id(&self) -> Result<String, Error> {
        self.validate()?;
        let descriptor = self.model.descriptor();
        let (name, full, _, pooling) = self.model.specification();
        let mut digest = blake3::Hasher::new();
        let pool_name = format!("{pooling:?}");
        digest.update(b"lens-offline-eval-v1/local/cosine/l2-after-prefix");
        digest.update(&self.artifact_digest);
        for value in [name, &pool_name, &descriptor.document_prefix, &descriptor.query_prefix] {
            digest.update(&(value.len() as u64).to_le_bytes());
            digest.update(value.as_bytes());
        }
        for n in [full, self.output_width, self.max_tokens] {
            digest.update(&(n as u64).to_le_bytes());
        }
        Ok(digest.finalize().to_hex().to_string())
    }
}

pub struct DenseReport {
    pub recipe_id: String,
    pub threshold: f64,
    pub batch_size: usize,
    pub indexing_time: Duration,
    pub raw_vector_bytes: usize,
    pub report: Report,
}

/// Retain only the current synthetic partition and discard it at run end.
/// Indexing time is separate from query embedding, exhaustive scoring and sorting.
pub fn dense_trial(profile: &LocalProfile<'_>, split: Split, current: &dyn Fn() -> bool)
    -> Result<DenseReport, Error>
{
    let recipe_id = profile.recipe_id()?;
    let descriptor = profile.model.descriptor();
    let mut previous = None;
    let mut rows = Vec::new();
    let mut indexing_time = Duration::ZERO;
    let mut raw_vector_bytes = 0;
    let report = evaluate(split, current, |request| {
        let key = (request.family, request.document_language);
        if previous != Some(key) {
            rows.clear();
            let start = Instant::now();
            let texts: Vec<_> = request.documents.iter()
                .map(|doc| prepare_document(&descriptor, &doc.text)).collect();
            rows = profile.encode(&texts, current)?;
            raw_vector_bytes += rows.len() * profile.output_width * size_of::<f32>();
            indexing_time += start.elapsed();
            previous = Some(key);
        }
        let start = Instant::now();
        let text = prepare_query(&descriptor, request.question);
        let query = profile.encode(&[text], current)?.pop().ok_or(Error::BadVector)?;
        let mut hits = Vec::new();
        for (doc, row) in request.documents.iter().zip(&rows) {
            let score = row.iter().zip(&query)
                .map(|(&x, &y)| f64::from(x) * f64::from(y)).sum::<f64>().clamp(-1.0, 1.0);
            if score >= profile.threshold { hits.push(Hit { id: doc.id, score }); }
        }
        hits.sort_by(|a, b| {
            if a.score == b.score { a.id.cmp(&b.id) } else { b.score.total_cmp(&a.score) }
        });
        Ok(request.reply(hits, start.elapsed()))
    })?;
    Ok(DenseReport {
        recipe_id, threshold: profile.threshold, batch_size: profile.batch_size,
        indexing_time, raw_vector_bytes, report,
    })
}

#[test]
fn qwen_prefix_is_normalized_after_width_selection() -> Result<(), Error> {
    struct Full;
    impl Embedder for Full {
        fn dimensions(&self) -> usize { 1024 }
        fn locality(&self) -> Locality { Locality::Local }
        fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, harw_lens_embed::EmbedError> {
            assert_eq!(texts[0], "Instruct: Retrieve the relevant passage for the given query.\nQuery:橋");
            assert_eq!(texts[1], "bridge");
            let mut row = vec![0.0; 1024];
            row[0] = 3.0;
            row[31] = 4.0;
            row[32] = 12.0;
            Ok(vec![row; texts.len()])
        }
    }
    let mut profile = LocalProfile {
        model: Model::Qwen06, artifact_digest: [9; 32], output_width: 32, max_tokens: 512,
        batch_size: 2, threshold: 0.0, encoder: &Full, token_count: &|_| Ok(8),
    };
    let digest = profile.recipe_id()?;
    let descriptor = profile.model.descriptor();
    let rows = profile.encode(&[
        prepare_query(&descriptor, "橋"), prepare_document(&descriptor, "bridge"),
    ], &|| true)?;
    assert_eq!(rows[0].len(), 32);
    assert!((rows[0][0] - 0.6).abs() < 1e-6);
    assert!((rows[0][31] - 0.8).abs() < 1e-6);
    profile.output_width = 512;
    assert_ne!(digest, profile.recipe_id()?);
    profile.output_width = 31;
    assert!(matches!(profile.recipe_id(), Err(Error::BadProfile)));
    Ok(())
}
