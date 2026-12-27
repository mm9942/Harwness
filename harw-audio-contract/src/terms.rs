//! Bounded decrypted view of ONE authorized partition. Never a global index.
use crate::{Collection, Selection, ContentDigest, term};
use std::ops::Range;
use zeroize::Zeroizing;

pub struct Row {
    pub id: [u8; 16],
    pub revision: u64,
    pub source: ContentDigest,
    pub transcript: ContentDigest,
    pub frames: Range<u32>,
    pub segment: Range<usize>,
    pub edit: Range<usize>,
    pub provenance: ContentDigest,
    pub expires: u64,
    before: Zeroizing<String>,
    after: Zeroizing<String>,
}

pub struct Window {
    bound: Collection,
    rows: Vec<Row>,
}

pub struct Hit<'a> {
    pub id: [u8; 16],
    pub revision: u64,
    pub term: &'a str,
}

impl Window {
    pub fn open(bound: Collection) -> Option<Self> {
        (bound.enabled && bound.epoch > 0).then_some(Self { bound, rows: Vec::new() })
    }

    /// The vault transaction supplies confirmed provenance, UTC seconds and
    /// a non-reusable row ID. This view never writes to the filesystem.
    pub fn add(&mut self, live: &Collection, now: u64, expires: u64,
               id: [u8; 16], provenance: ContentDigest, pair: &Selection<'_>) -> bool {
        if live != &self.bound || id == [0; 16] || expires <= now
            || expires - now > 30 * 86400 || self.rows.iter().any(|r| r.id == id)
            || pair.collection != live
        { return false; }
        self.rows.retain(|r| r.expires > now);
        if self.rows.len() >= 256 { return false; }
        self.rows.push(Row {
            id, revision: 1, source: pair.clip.digest(), transcript: pair.transcript_hash,
            frames: pair.segment.frames.clone(), segment: pair.segment.bytes.clone(),
            edit: pair.bytes.clone(), provenance, expires,
            before: Zeroizing::new(pair.before.to_owned()),
            after: Zeroizing::new(pair.after.to_owned()),
        });
        true
    }

    pub fn remove(&mut self, live: &Collection, id: [u8; 16], rev: u64) -> bool {
        if live != &self.bound { return false; }
        let n = self.rows.len();
        self.rows.retain(|r| r.id != id || r.revision != rev);
        self.rows.len() < n
    }

    /// Query one source term at a time. Conflicting replacements are ambiguous.
    pub fn lookup(&self, live: &Collection, lookup_allowed: bool, now: u64,
                  queries: &[&str]) -> Vec<Hit<'_>> {
        let mut out: Vec<Hit<'_>> = Vec::new();
        if live != &self.bound || !lookup_allowed || queries.len() > 8
            || queries.iter().any(|q| !term(q)) { return out; }
        let mut left = 512;
        for q in queries {
            let mut rows = self.rows.iter().rev()
                .filter(|r| r.expires > now && r.before.as_str() == *q);
            let Some(r) = rows.next() else { continue; };
            let value = r.after.as_str();
            if rows.any(|other| other.after.as_str() != value) || value.len() > left
                || out.iter().any(|h| h.term == value) { continue; }
            left -= value.len();
            out.push(Hit { id: r.id, revision: r.revision, term: value });
        }
        out
    }

    pub fn revoke(self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clip, Segment, select};

    #[test]
    fn search_checks_grant_conflict_expiry_and_delete() {
        let grant = |epoch| Collection {
            partition: ContentDigest::of(b"local-domain-de"), epoch, enabled: true,
        };
        let live = grant(1);
        let mut bank = Window::open(grant(1)).unwrap();
        let clip = Clip::from_pcm(&[0, 0]).unwrap();
        let span = Segment { frames: 0..1, bytes: 0..3 };
        for (i, replacement) in [(1, "Mia"), (2, "Mai")] {
            let pair = select(&live, &live, &clip, "Mya", &span, 0..3, replacement).unwrap();
            assert!(bank.add(&live, 1, 10, [i; 16], ContentDigest::of(&[i]), &pair));
        }
        let q = &["Mya"];
        assert!(bank.lookup(&live, true, 2, q).is_empty());
        assert!(bank.remove(&live, [2; 16], 1));
        assert!(bank.lookup(&grant(2), true, 2, q).is_empty());
        assert!(bank.lookup(&live, false, 2, q).is_empty());
        assert_eq!(bank.lookup(&live, true, 2, q)[0].term, "Mia");
        assert!(bank.lookup(&live, true, 10, q).is_empty());
    }
}
