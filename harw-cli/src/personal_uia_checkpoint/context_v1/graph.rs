//! Rebuildable bounded projection. Only the authenticated owner supplies events.
//! Each partition represents ONE pre-authorized release view. No wire decoder.
use harw_types::ContentDigest as D;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) enum Kind {
    Actor, Session, Turn, Plan, Task, Cycle, Job, Attempt, Tool, Artifact,
    Source, Note, Summary, Inference,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) struct Key {
    pub(in super::super) kind: Kind,
    // Domain-separated digest of partition, issuer, native ID and incarnation.
    pub(in super::super) id: D,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) struct Version {
    pub(in super::super) key: Key,
    pub(in super::super) revision: u64,
    pub(in super::super) witness: D,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) enum Edge {
    Owns, Contains, Advances, Dispatches, Invokes, Produces, Cites, Covers, Links,
}

impl Edge {
    fn accepts(self, from: Kind, to: Kind) -> bool {
        use Kind::*;
        match self {
            Self::Owns => from == Actor && to == Session,
            Self::Contains => matches!((from, to),
                (Session, Turn) | (Plan, Task) | (Job, Attempt)),
            Self::Advances => from == Task && to == Cycle,
            Self::Dispatches => matches!(from, Task | Cycle) && to == Job,
            Self::Invokes => matches!(from, Turn | Attempt) && to == Tool,
            Self::Produces => from == Tool && to == Artifact,
            Self::Cites => matches!(from, Artifact | Inference)
                && matches!(to, Source | Turn),
            Self::Covers => from == Summary && to == Turn,
            Self::Links => from == Note && matches!(to, Note | Task | Job | Source),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in super::super) enum Class { Raw, Summary, Inferred }

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct EvidenceRefV1 {
    pub(in super::super) version: Version,
    // Native source span and units are committed by version.witness.
    pub(in super::super) source: D,
    pub(in super::super) span: D,
    pub(in super::super) class: Class,
    pub(in super::super) bytes: u32,
    pub(in super::super) tokens: u32,
    // Same authorized custody, representation and trust bucket only.
    pub(in super::super) content: D,
}

#[derive(Clone, PartialEq, Eq)]
pub(in super::super) struct Row {
    pub(in super::super) evidence: EvidenceRefV1,
    pub(in super::super) owner: D,
    pub(in super::super) actor: D,
    pub(in super::super) recorded_at: i64,
    // Relations are assertions made at this row's revision.
    pub(in super::super) edges: BTreeSet<(Edge, Version)>,
}

#[derive(Clone, PartialEq, Eq)]
pub(in super::super) struct Delta {
    pub(in super::super) scope: D,
    pub(in super::super) ordinal: u64,
    pub(in super::super) event: D,
    pub(in super::super) version: Version,
    pub(in super::super) row: Option<Row>, // None = authoritative tombstone
}

pub(in super::super) struct Graph {
    scope: D,
    ordinal: u64,
    last: Option<Delta>,
    rows: BTreeMap<Key, Row>,
    retired: BTreeSet<Key>,
    stale: bool,
}

pub(in super::super) struct SnapshotV1 {
    pub(in super::super) scope: D,
    pub(in super::super) generation: u64,
    pub(in super::super) evidence: Vec<EvidenceRefV1>,
    pub(in super::super) bounded: bool,
}

impl Graph {
    pub(in super::super) fn new(scope: D) -> Self {
        Self { scope, ordinal: 0, last: None, rows: BTreeMap::new(),
               retired: BTreeSet::new(), stale: false }
    }

    // One dense owner-local projection ordinal, independent of source sequences.
    // On any gap discard this view and rebuild from an authoritative manifest.
    pub(in super::super) fn apply(&mut self, delta: Delta) -> Option<()> {
        if self.stale || delta.scope != self.scope { return None; }
        if self.last.as_ref() == Some(&delta) {
            return Some(());
        }
        self.stale = true;
        let v = delta.version;
        if self.ordinal.checked_add(1)? != delta.ordinal
            || self.retired.contains(&v.key)
            || self.rows.get(&v.key).is_some_and(|r| r.evidence.version.revision >= v.revision)
            || (!self.rows.contains_key(&v.key) && self.rows.len() + self.retired.len() >= 4096)
        { return None; }
        if let Some(row) = &delta.row {
            let item = row.evidence;
            let class = match v.key.kind {
                Kind::Summary => Class::Summary,
                Kind::Inference => Class::Inferred,
                _ => Class::Raw,
            };
            if item.version != v || item.class != class || row.edges.len() > 16
                || (class != Class::Raw && row.edges.is_empty())
                || row.edges.iter().any(|(edge, target)| {
                    target.key == v.key || !edge.accepts(v.key.kind, target.key.kind)
                        || !self.current(*target)
                })
            { return None; }
            self.rows.insert(v.key, row.clone());
        } else {
            self.rows.remove(&v.key);
            self.retired.insert(v.key);
        }
        // Derived rows point only to raw Turn/Source. One bounded pass suffices.
        // Never retarget an assertion to a newer version by ID.
        let invalid: Vec<_> = self.rows.iter().filter_map(|(k, row)| {
            (row.evidence.class != Class::Raw
                && row.edges.iter().any(|(_, target)| !self.current(*target)))
                .then_some(*k)
        }).collect();
        for key in invalid {
            self.rows.remove(&key);
            self.retired.insert(key);
        }
        self.ordinal = delta.ordinal;
        self.last = Some(delta);
        self.stale = false;
        Some(())
    }

    fn current(&self, v: Version) -> bool {
        self.rows.get(&v.key).is_some_and(|r| r.evidence.version == v)
    }

    // Background traversal only. Input must be an exact live release view.
    // Revalidate this view at use. No filtered counts or cross-partition lookup.
    pub(in super::super) fn snapshot(&self, scope: D, root: Version, bytes: u32, tokens: u32)
        -> Option<SnapshotV1>
    {
        if self.stale || self.scope != scope || !self.current(root) { return None; }
        let mut todo = VecDeque::from([(root, 0_u8)]);
        let mut visited = BTreeSet::new();
        let mut unique = BTreeSet::new();
        let mut examined = 0;
        let mut room = (bytes, tokens);
        let mut out = SnapshotV1 { scope, generation: self.ordinal,
                                  evidence: Vec::new(), bounded: false };
        while let Some((v, depth)) = todo.pop_front() {
            if visited.contains(&v) || !self.current(v) { continue; }
            if visited.len() == 64 || out.evidence.len() == 16 {
                out.bounded = true;
                break;
            }
            visited.insert(v);
            let row = self.rows.get(&v.key)?;
            let e = row.evidence;
            if e.bytes != 0 && e.tokens != 0 && !unique.contains(&(e.class, e.content)) {
                if e.bytes <= room.0 && e.tokens <= room.1 {
                    room.0 -= e.bytes;
                    room.1 -= e.tokens;
                    unique.insert((e.class, e.content));
                    out.evidence.push(e);
                } else { out.bounded = true; }
            }
            if depth == 2 { continue; }
            for (_, target) in &row.edges {
                if examined == 128 { out.bounded = true; break; }
                examined += 1;
                todo.push_back((*target, depth + 1));
            }
        }
        Some(out)
    }
}

// Exact source ranges in the authorized visible item stream, before extraction.
#[derive(Clone)]
pub(in super::super) struct ReleasedSpan {
    pub(in super::super) item: EvidenceRefV1,
    pub(in super::super) visible: std::ops::Range<u64>,
}

impl Graph {
    // Called once at owner admission and again on the worker's actual inputs.
    // Fixed-width encoding. No borrowed text enters the persisted graph.
    pub(in super::super) fn bind_prefix(
        &self, scope: D, policy: D, prefix: D, covered: u64,
        spans: &[ReleasedSpan], blocks: &[super::summary::ClosedBlock<'_>],
    ) -> Option<D> {
        if self.stale || self.scope != scope || spans.is_empty()
            || spans.len() > 16 || blocks.len() != spans.len()
        { return None; }
        let mut encoded = b"harw:context-compact:extract-v1\0".to_vec();
        for d in [scope, policy, prefix] { encoded.extend_from_slice(d.as_bytes()); }
        encoded.extend_from_slice(&covered.to_be_bytes());
        let mut cursor = 0;
        let mut remaining = 128 * 1024_usize;
        let mut seen = BTreeSet::new();
        for (span, block) in spans.iter().zip(blocks) {
            let item = span.item;
            let v = item.version;
            remaining = remaining.checked_sub(block.text.len())?;
            if span.visible.start != cursor || span.visible.end <= cursor
                || span.visible.end > covered || !seen.insert(v.key)
                || item.class != Class::Raw || v.key.kind != Kind::Turn
                || self.rows.get(&v.key)?.evidence != item
                || block.text.is_empty() || D::of(block.text.as_bytes()) != block.digest
            { return None; }
            cursor = span.visible.end;
            encoded.extend_from_slice(&cursor.to_be_bytes());
            encoded.extend_from_slice(&v.revision.to_be_bytes());
            for d in [v.key.id, v.witness, item.source, item.span, item.content, block.digest] {
                encoded.extend_from_slice(d.as_bytes());
            }
        }
        (cursor == covered).then(|| D::of(&encoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn delta(n: u64, kind: Kind, id: &[u8]) -> Delta {
        let d = D::of(id);
        let version = Version { key: Key { kind, id: d }, revision: n, witness: d };
        Delta { scope: D::of(b"owner"), ordinal: n, event: D::of(&n.to_be_bytes()),
            version, row: Some(Row { owner: d, actor: d, recorded_at: 1,
                evidence: EvidenceRefV1 { version, source: d, span: d, content: D::of(b"same"),
                    bytes: 4, tokens: 2, class: if kind == Kind::Summary {
                        Class::Summary
                    } else { Class::Raw } },
                edges: BTreeSet::new() }) }
    }

    #[test]
    fn manifest_covers_omitted_blocks_order_and_visible_positions() -> Result<(), &'static str> {
        use super::super::summary::ClosedBlock;
        let scope = D::of(b"owner");
        let policy = D::of(b"released");
        let prefix = D::of(b"prefix");
        let mut g = Graph::new(scope);
        let first = delta(1, Kind::Turn, b"a");
        let next = delta(2, Kind::Turn, b"b");
        let mut spans = [
            ReleasedSpan { item: first.row.as_ref().ok_or("first")?.evidence, visible: 0..2 },
            ReleasedSpan { item: next.row.as_ref().ok_or("next")?.evidence, visible: 2..5 },
        ];
        g.apply(first).ok_or("apply first")?;
        g.apply(next).ok_or("apply next")?;
        let mut blocks = [
            ClosedBlock { text: "one", digest: D::of(b"one") },
            ClosedBlock { text: "two", digest: D::of(b"two") },
        ];
        let original = g.bind_prefix(scope, policy, prefix, 5, &spans, &blocks).ok_or("bind")?;
        blocks.swap(0, 1);
        assert_ne!(g.bind_prefix(scope, policy, prefix, 5, &spans, &blocks), Some(original));
        blocks.swap(0, 1);
        assert!(g.bind_prefix(scope, policy, prefix, 5, &spans, &blocks[..1]).is_none());
        if let Some(last) = spans.last_mut() { last.visible.start = 3; }
        assert!(g.bind_prefix(scope, policy, prefix, 5, &spans, &blocks).is_none());
        Ok(())
    }

    #[test]
    fn manifest_rejects_replaced_source_even_if_text_matches() -> Result<(), &'static str> {
        use super::super::summary::ClosedBlock;
        let scope = D::of(b"owner");
        let mut g = Graph::new(scope);
        let row = delta(1, Kind::Turn, b"x");
        let spans = [ReleasedSpan { item: row.row.as_ref().ok_or("row")?.evidence, visible: 0..2 }];
        let blocks = [ClosedBlock { text: "same", digest: D::of(b"same") }];
        g.apply(row).ok_or("apply")?;
        assert!(g.bind_prefix(scope, scope, scope, 2, &spans, &blocks).is_some());
        g.apply(delta(2, Kind::Turn, b"x")).ok_or("replace")?;
        assert!(g.bind_prefix(scope, scope, scope, 2, &spans, &blocks).is_none());
        Ok(())
    }

    #[test]
    fn replay_is_idempotent_gap_quarantines_view() {
        let scope = D::of(b"owner");
        let mut g = Graph::new(scope);
        let root = delta(1, Kind::Turn, b"x").version;
        for _ in 0..2 { assert!(g.apply(delta(1, Kind::Turn, b"x")).is_some()); }
        assert!(g.snapshot(D::of(b"other"), root, 4, 2).is_none());
        assert!(g.snapshot(scope, root, 4, 2).is_some());
        assert!(g.apply(delta(3, Kind::Turn, b"y")).is_none());
        assert!(g.snapshot(scope, root, 4, 2).is_none());
    }

    #[test]
    fn conflicting_replay_quarantines_even_with_same_event_id() {
        let scope = D::of(b"owner");
        let mut g = Graph::new(scope);
        let mut event = delta(1, Kind::Turn, b"visible");
        let root = event.version;
        assert!(g.apply(event.clone()).is_some());
        event.row = None;
        assert!(g.apply(event).is_none());
        assert!(g.snapshot(scope, root, 4, 2).is_none());
    }

    #[test]
    fn source_deletion_invalidates_summary_and_blocks_revival() {
        let scope = D::of(b"owner");
        let mut g = Graph::new(scope);
        let input = delta(1, Kind::Turn, b"item");
        let mut derived = delta(2, Kind::Summary, b"extract");
        let root = derived.version;
        if let Some(row) = &mut derived.row { row.edges.insert((Edge::Covers, input.version)); }
        assert!(g.apply(input).is_some());
        assert!(g.apply(derived).is_some());
        assert!(g.snapshot(scope, root, 8, 4).is_some_and(|s| s.evidence.len() == 2));
        let mut gone = delta(3, Kind::Turn, b"item");
        gone.row = None;
        assert!(g.apply(gone).is_some());
        assert!(g.snapshot(scope, root, 8, 4).is_none());
        assert!(g.apply(delta(4, Kind::Turn, b"item")).is_none());
    }

    #[test]
    fn equal_content_collapses_only_in_view() {
        let scope = D::of(b"owner");
        let mut g = Graph::new(scope);
        let target = delta(1, Kind::Note, b"a");
        let mut note = delta(2, Kind::Note, b"b");
        let root = note.version;
        if let Some(row) = &mut note.row { row.edges.insert((Edge::Links, target.version)); }
        assert!(g.apply(target).is_some());
        assert!(g.apply(note).is_some());
        assert!(g.snapshot(scope, root, 4, 2).is_some_and(|s| s.evidence.len() == 1));
        assert!(g.snapshot(scope, root, 3, 2).is_some_and(|s| s.bounded && s.evidence.is_empty()));
        assert_eq!(g.rows.len(), 2);
    }
}
