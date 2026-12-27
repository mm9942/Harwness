//! Local, request-bound rescoring of an already scoped Lens prefix.
//!
//! The caller owns retrieval authorization and the live invocation journal.
//! No network client, model loader, persistence or implicit fallback lives here.

use harw_lens_rank::{MAX_RERANK_PREFIX, rerank_prefix};
use harw_lens_types::Ranked;
use std::num::NonZeroU64;

/// Closed set of local scorer contracts. A profile grants no execution rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Synthetic fixture scores only.
    ReplayV1,
    /// Official yes/no template with a fixed retrieval instruction.
    Qwen3SmallV1,
    /// Raw sequence-classification logits, without sigmoid.
    BgeM3V1,
}

/// Scores from different spaces are never added to the original Lens score.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    /// Score in `[0, 1]`, without any claim of domain calibration.
    Unit,
    /// Unbounded finite logit.
    Logit,
}

/// The caller supplies logits from the model head specified by the profile.
pub enum Head {
    /// Last-token logits of "yes" and "no" under the fixed Qwen template.
    YesNo { yes: f32, no: f32 },
    /// A single unnormalized BGE classification logit.
    Single(f32),
}

/// Pin the model and tokenizer source. The host separately pins the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// Stable identifier of the complete scoring recipe.
    pub id: &'static str,
    /// Publisher repository, or a synthetic namespace for replay.
    pub model: &'static str,
    /// Immutable source revision, or a versioned fixture.
    pub revision: &'static str,
    /// Meaning of the new score.
    pub scale: Scale,
}

impl Profile {
    /// Interpret model outputs in their own score space.
    /// Reject nonfinite values, replay profiles and mismatched heads.
    #[must_use]
    pub fn interpret(self, head: Head) -> Option<f32> {
        match (self, head) {
            (Self::Qwen3SmallV1, Head::YesNo { yes, no })
                if yes.is_finite() && no.is_finite() =>
            {
                // Two-class softmax with no positive exponent.
                let delta = f64::from(yes) - f64::from(no);
                let e = (-delta.abs()).exp();
                let p = if delta >= 0.0 { 1.0 } else { e };
                Some((p / (1.0 + e)) as f32)
            }
            (Self::BgeM3V1, Head::Single(value)) if value.is_finite() => Some(value),
            _ => None,
        }
    }

    /// Fixed instruction for the upstream Qwen yes/no scoring template.
    /// Other profiles do not add any prompt.
    #[must_use]
    pub const fn instruction(self) -> Option<&'static str> {
        match self {
            Self::Qwen3SmallV1 => Some(
                "Given a web search query, retrieve relevant passages that answer the query",
            ),
            Self::ReplayV1 | Self::BgeM3V1 => None,
        }
    }

    /// Resolve a local recipe without fetching anything.
    #[must_use]
    pub const fn spec(self) -> Spec {
        match self {
            Self::ReplayV1 => Spec {
                id: "harw.rerank.fixture.v1",
                model: "urn:harw:fixture:lens-three:v1",
                revision: "v1",
                scale: Scale::Unit,
            },
            Self::Qwen3SmallV1 => Spec {
                id: "harw.rerank.qwen3-06b.yes-no.v1",
                model: "Qwen/Qwen3-Reranker-0.6B",
                revision: "e61197ed45024b0ed8a2d74b80b4d909f1255473",
                scale: Scale::Unit,
            },
            Self::BgeM3V1 => Spec {
                id: "harw.rerank.bge-v2-m3.raw.v1",
                model: "BAAI/bge-reranker-v2-m3",
                revision: "79c481748842b7efa0a12db59915db91731f0b93",
                scale: Scale::Logit,
            },
        }
    }
}

/// Stable within the authorized snapshot. Never derive an ID from private text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Witness {
    /// Owner-assigned occurrence, distinct even for identical text.
    pub occurrence: NonZeroU64,
    /// Owner-verified source revision.
    pub revision: NonZeroU64,
}

/// The owner validates the exact window, source span and digest before use.
#[derive(Clone, Copy)]
pub struct Candidate<'a> {
    /// Scoped occurrence and revision.
    pub witness: Witness,
    /// Original evidence, including its unchanged retrieval score.
    pub hit: &'a Ranked,
}

/// The complete authorized scoring prefix, in the original fused order.
pub struct Request<'a> {
    /// Recipe selected by the host.
    pub profile: Profile,
    /// Owner-local reference to a specific ordered pool and policy epoch.
    pub snapshot: NonZeroU64,
    /// Query permitted for the selected local scorer.
    pub query: &'a str,
    /// Exactly the requested prefix. Leave any suffix with the caller.
    pub prefix: &'a [Candidate<'a>],
}

/// A fresh, never-reused correlation handle issued by the runtime owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ticket(pub u128);

/// Minimal borrowed inputs for a trusted, network-isolated local backend.
pub struct Batch<'a> {
    /// Opaque request correlation only.
    pub ticket: Ticket,
    /// Pinned recipe for the invocation.
    pub profile: Profile,
    /// Authorized query.
    pub query: &'a str,
    /// Zero-based slots. No provenance, paths, grants or retrieval scores.
    pub windows: &'a [&'a str],
}

/// Decoded local response. The decoder must enforce byte and row caps first.
pub struct Reply {
    /// Must match this invocation.
    pub ticket: Ticket,
    /// Actual scoring recipe used in this response.
    pub profile: Profile,
    /// Zero-based slots in arbitrary order. One finite value per slot.
    pub scores: Vec<(usize, f32)>,
}

/// The local owner provides a scorer only after authorizing the whole batch.
pub trait LocalScorer {
    /// Return None for an uncertain invocation. Never auto-retry.
    fn score(&mut self, batch: Batch<'_>) -> Option<Reply>;
}

/// Report the outcome to the existing settlement and reconciliation owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The complete response matches the dispatch.
    Valid,
    /// Response was received but could not be used.
    Invalid,
    /// Owner journal reconciliation is required.
    Unknown,
}

/// Implement only in the trusted runtime. Keep handles and credentials private.
pub trait Owner {
    /// Local implementation selected by the host, never by a model argument.
    type Scorer: LocalScorer;

    /// Preflight the complete scope before this adapter inspects any content.
    /// This check must never reserve, dispatch or make an external call.
    fn allows(&self, request: &Request<'_>) -> bool;

    /// Check every grant, source, deadline, model pin, exact token budget and
    /// local route. Reserve once and bind the ticket to the full request.
    /// Deny stale, partial or unverifiable requests. Do not hold a store lock
    /// over inference. The scorer must fence dispatch immediately before use.
    fn authorize(&mut self, request: &Request<'_>) -> Option<(Ticket, Self::Scorer)>;

    /// Consume the ticket once. Recheck liveness and all bindings, then settle
    /// or reconcile. Only a current, settled Valid outcome can be released.
    fn finish(&mut self, request: &Request<'_>, ticket: Ticket, outcome: Outcome) -> bool;
}

/// Local result in output order. The input slot is zero-based.
pub struct Row<'a> {
    /// Original candidate with source, span, digest and baseline score.
    pub candidate: Candidate<'a>,
    /// Position in the request, used to recover the owner-held witness map.
    pub input_slot: usize,
    /// Score in the scale of the selected profile.
    pub score: f32,
}

/// A local result, with no wire serialization or automatic log formatting.
pub struct Selection<'a> {
    /// Stable recipe, model revision and score semantics.
    pub spec: Spec,
    /// Original owner snapshot. Check it again at the final sink.
    pub snapshot: NonZeroU64,
    /// New ordering, including original provenance.
    pub rows: Vec<Row<'a>>,
}

/// No error carries input text, raw backend data, or an automatic retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Malformed or over-budget local input.
    Input,
    /// Authorization or reservation failed before dispatch.
    Denied,
    /// Ticket, recipe, slots or scores failed validation.
    InvalidReply,
    /// Invocation or settlement needs owner reconciliation.
    Unsettled,
}

fn decode<'a>(
    request: &Request<'a>,
    ticket: Ticket,
    reply: Reply,
) -> Option<Vec<Row<'a>>> {
    let n = request.prefix.len();
    if reply.ticket != ticket || reply.profile != request.profile || reply.scores.len() != n {
        return None;
    }
    let mut rows: Vec<_> = request
        .prefix
        .iter()
        .enumerate()
        .map(|(input_slot, &candidate)| Row {
            candidate,
            input_slot,
            score: 0.0,
        })
        .collect();
    let scale = request.profile.spec().scale;
    for &(slot, value) in &reply.scores {
        if scale == Scale::Unit && !(0.0..=1.0).contains(&value) {
            return None;
        }
        rows.get_mut(slot)?.score = value;
    }
    // Validates completeness, duplicates and finite logits before reordering.
    rerank_prefix(&mut rows, &reply.scores).then_some(rows)
}

/// Score a preauthorized prefix without modifying the original retrieval list.
///
/// # Errors
/// A failed or uncertain operation releases no ranking. Only the host may
/// decide whether the original local list is still authorized for delivery.
pub fn select<'a>(
    owner: &mut impl Owner,
    request: &Request<'a>,
) -> Result<Selection<'a>, Failure> {
    let n = request.prefix.len();
    if !(2..=MAX_RERANK_PREFIX).contains(&n) {
        return Err(Failure::Input);
    }
    if !owner.allows(request) {
        return Err(Failure::Denied);
    }
    if request.query.len() > 1024 || request.query.trim().is_empty() {
        return Err(Failure::Input);
    }
    let mut bytes = request.query.len();
    for (i, item) in request.prefix.iter().enumerate() {
        let text = &item.hit.chunk.text;
        if text.len() > 4096
            || text.trim().is_empty()
            || !item.hit.score.is_finite()
            || request.prefix[..i]
                .iter()
                .any(|other| other.witness.occurrence == item.witness.occurrence)
        {
            return Err(Failure::Input);
        }
        bytes += text.len();
    }
    if bytes > 32 * 1024 {
        return Err(Failure::Input);
    }

    let (ticket, mut scorer) = owner.authorize(request).ok_or(Failure::Denied)?;
    let windows: Vec<_> = request
        .prefix
        .iter()
        .map(|item| item.hit.chunk.text.as_str())
        .collect();
    let response = scorer.score(Batch {
        ticket,
        profile: request.profile,
        query: request.query,
        windows: &windows,
    });
    drop(scorer);
    let (outcome, result) = match response {
        None => (Outcome::Unknown, Err(Failure::Unsettled)),
        Some(reply) => match decode(request, ticket, reply) {
            Some(rows) => (Outcome::Valid, Ok(rows)),
            None => (Outcome::Invalid, Err(Failure::InvalidReply)),
        },
    };
    if !owner.finish(request, ticket, outcome) {
        return Err(Failure::Unsettled);
    }
    Ok(Selection {
        spec: request.profile.spec(),
        snapshot: request.snapshot,
        rows: result?,
    })
}
