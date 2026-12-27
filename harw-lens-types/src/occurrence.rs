//! In-memory sidecars for explicitly scoped retrieval. No wire-format changes.
use crate::{ByteSpan, Chunk, ChunkDigest, SourceRef};
use harw_digest::ContentDigest;

/// Host-issued identity of one authorized read. Identifiers confer no authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Scope {
    /// Stable namespace for the permitted partition.
    pub partition: u128,
    /// Pinned grant, policy, purpose, projection and data generation.
    pub snapshot: u128,
}

/// Immutable source version within a read. Never derive these IDs from text.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Revision {
    pub scope: Scope,
    pub source: u128,
    pub revision: u128,
}

/// Stable citation within a partition. Snapshot freshness is checked separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct OccurrenceId {
    pub partition: u128,
    pub source: u128,
    pub revision: u128,
    pub start: usize,
    pub end: usize,
}

/// A canonical row. The owner authenticates the source and its released UTF-8 projection.
pub struct Occurrence {
    revision: Revision,
    chunk: Chunk,
}

impl Occurrence {
    /// Slice the exact projected bytes, rejecting empty, inverted or split UTF-8 spans.
    #[must_use]
    pub fn from_span(
        revision: Revision,
        source: &SourceRef,
        projection: &str,
        span: ByteSpan,
    ) -> Option<Self> {
        let text = projection.get(span.start..span.end)?;
        if text.is_empty() {
            return None;
        }
        Some(Self {
            revision,
            chunk: Chunk {
                source: source.clone(),
                span,
                text: text.to_owned(),
                digest: ChunkDigest(ContentDigest::of(text.as_bytes())),
            },
        })
    }

    #[must_use]
    pub fn revision(&self) -> Revision {
        self.revision
    }

    #[must_use]
    pub fn chunk(&self) -> &Chunk {
        &self.chunk
    }

    #[must_use]
    pub fn id(&self) -> OccurrenceId {
        OccurrenceId {
            partition: self.revision.scope.partition,
            source: self.revision.source,
            revision: self.revision.revision,
            start: self.chunk.span.start,
            end: self.chunk.span.end,
        }
    }
}
