//! A deterministic consumer of the actual Lens indexes, fusion and packing.
//! This synthetic scorer proves no model quality or production authorization.
mod config;
#[cfg(test)]
mod tests;

use std::num::NonZeroU64;

use config::{CASES, LIMIT, PACK_BUDGET, PROFILE, QUERY, QUERY_VECTOR, RRF_K, RUN, SNAPSHOT};
use harw_lens_federation::rerank::{
    Batch, Candidate, LocalScorer, Outcome, Owner, Reply, Request, Ticket, Witness, select,
};
use harw_lens_index::{Bm25Index, FlatIndex, IndexError, Query, VectorIndex};
use harw_lens_rank::{pack, rrf_fuse};
use harw_lens_types::{
    BudgetSpec, ByteSpan, BytesOverFour, Chunk, ChunkDigest, IndexManifest, Locality, Metric,
    Ranked, SourceRef,
};
use harw_types::ContentDigest;

fn chunk(case: &config::Fixture) -> Chunk {
    Chunk {
        digest: ChunkDigest(ContentDigest::of(case.text.as_bytes())),
        source: SourceRef::Artifact {
            id: case.id.to_owned(),
        },
        span: ByteSpan {
            start: 0,
            end: case.text.len(),
        },
        text: case.text.to_owned(),
    }
}

fn pool() -> Result<Vec<Ranked>, IndexError> {
    let source = CASES
        .iter()
        .map(|case| format!("{}:{}", case.id, case.text))
        .collect::<Vec<_>>()
        .join("\n");
    let manifest = IndexManifest {
        model: "synthetic/fixed-dot-v1".to_owned(),
        locality: Locality::Local,
        chunker_version: 1,
        visibility: "fixture-only".to_owned(),
        metric: Metric::DotProduct,
        source_set_digest: ContentDigest::of(source.as_bytes()),
    };
    let lexical = Bm25Index::build(manifest.clone(), CASES.iter().map(chunk).collect());
    let dense = FlatIndex::build(
        manifest.clone(),
        CASES.iter().map(|c| (chunk(c), c.vector.to_vec())).collect(),
    )?;
    let query = Query {
        embedding: Some(QUERY_VECTOR.to_vec()),
        text: Some(QUERY.to_owned()),
        manifest,
    };
    let lists = [lexical.search(&query, LIMIT)?, dense.search(&query, LIMIT)?];
    Ok(rrf_fuse(&lists, RRF_K))
}

fn candidates(hits: &[Ranked]) -> Option<Vec<Candidate<'_>>> {
    hits.iter()
        .map(|hit| {
            let case = CASES.iter().find(|c| hit.chunk == chunk(c))?;
            Some(Candidate {
                witness: Witness {
                    occurrence: NonZeroU64::new(case.key)?,
                    revision: NonZeroU64::MIN,
                },
                hit,
            })
        })
        .collect()
}

fn request<'a>(items: &'a [Candidate<'a>]) -> Option<Request<'a>> {
    Some(Request {
        profile: PROFILE,
        snapshot: NonZeroU64::new(SNAPSHOT)?,
        query: QUERY,
        prefix: items,
    })
}

struct Replay;

impl LocalScorer for Replay {
    fn score(&mut self, batch: Batch<'_>) -> Option<Reply> {
        if batch.profile != PROFILE || batch.query != QUERY {
            return None;
        }
        // Deliberately return rows in reverse slot order.
        let scores = batch
            .windows
            .iter()
            .enumerate()
            .rev()
            .map(|(slot, text)| {
                let case = CASES.iter().find(|c| c.text == *text)?;
                Some((slot, case.score))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Reply {
            ticket: batch.ticket,
            profile: batch.profile,
            scores,
        })
    }
}

// Single-use, in-memory fixture only. Real authority belongs to the live host.
#[derive(Default)]
struct FixtureOwner {
    used: bool,
    open: bool,
}

impl Owner for FixtureOwner {
    type Scorer = Replay;

    fn allows(&self, req: &Request<'_>) -> bool {
        req.profile == PROFILE
            && req.snapshot.get() == SNAPSHOT
            && req.query == QUERY
            && req.prefix.len() == LIMIT
            && req.prefix.iter().all(|row| {
                row.witness.revision == NonZeroU64::MIN
                    && CASES.iter().any(|c| {
                        row.witness.occurrence.get() == c.key && row.hit.chunk == chunk(c)
                    })
            })
    }

    fn authorize(&mut self, req: &Request<'_>) -> Option<(Ticket, Replay)> {
        if self.used || !self.allows(req) {
            return None;
        }
        self.used = true;
        self.open = true;
        Some((Ticket(1), Replay))
    }

    fn finish(&mut self, req: &Request<'_>, ticket: Ticket, outcome: Outcome) -> bool {
        std::mem::take(&mut self.open)
            && ticket == Ticket(1)
            && outcome == Outcome::Valid
            && self.allows(req)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let hits = pool()?;
    let items = candidates(&hits).ok_or("fixture identity mismatch")?;
    let req = request(&items).ok_or("bad snapshot")?;
    let mut owner = FixtureOwner::default();
    let result = select(&mut owner, &req).map_err(|_| "replay rejected")?;
    let ordered: Vec<Ranked> = result
        .rows
        .iter()
        .map(|row| row.candidate.hit.clone())
        .collect();
    let budget = BudgetSpec { total: PACK_BUDGET };
    let before = pack(&hits, &BytesOverFour, &budget);
    let after = pack(&ordered, &BytesOverFour, &budget);
    println!("{RUN} {} @ {}", result.spec.id, result.spec.revision);
    for (rank, row) in result.rows.iter().enumerate() {
        let key = row.candidate.witness.occurrence.get();
        let case = CASES.iter().find(|c| c.key == key).ok_or("unknown slot")?;
        println!(
            "id={} input={} output={} baseline={} score={} grade={}",
            case.id,
            row.input_slot + 1,
            rank + 1,
            row.candidate.hit.score,
            row.score,
            case.grade
        );
    }
    if before.selected.first().map(|r| &r.chunk) != Some(&chunk(&CASES[0]))
        || after.selected.first().map(|r| &r.chunk) != Some(&chunk(&CASES[1]))
    {
        return Err("unexpected fixture selection".into());
    }
    println!("packed top changed from fixture-network to fixture-timeout");
    Ok(())
}
