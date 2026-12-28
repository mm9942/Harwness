//! Data inside the existing recipient-sealed Resolve envelope. No RPC or
//! authorization surface. Targets come from the reviewed native page only.
use super::SealedReceipt;
use harw_types::WorkId;
use serde::{Deserialize, Serialize};

pub mod literal_translation;
pub mod offer;
pub mod offer_transport;

pub type Digest = [u8; 32];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageProjection {
    pub document: u64,
    pub revision: u64,
    pub slot_ids: Vec<u64>,
    pub originals: Digest,
    pub manifest: Digest,
    pub source_hash: Digest,
    pub protected_group: Digest,
    pub input: Digest,
    pub projection: Digest,
    pub route: Digest,
}

fn admissible(text: &str) -> bool {
    text.len() <= 4096 && !text.trim().is_empty()
        && !text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
}

/// Commit to original literal values and stable IDs in compiler order.
/// Never retain raw source bytes in the receipt.
pub fn source_digest<'a>(
    document: u64, revision: u64, slots: impl IntoIterator<Item = (u64, &'a str)>,
) -> Option<Digest> {
    if document == 0 || revision == 0 { return None; }
    let mut h = blake3::Hasher::new_derive_key("harwness.app-adapter.page-source.v2");
    h.update(&document.to_be_bytes());
    h.update(&revision.to_be_bytes());
    let mut ids = Vec::new();
    let mut bytes = 0;
    for (id, text) in slots {
        if ids.len() >= 64 || id == 0 || ids.contains(&id) || !admissible(text) {
            return None;
        }
        bytes += text.len();
        if bytes > 32768 { return None; }
        ids.push(id);
        h.update(&id.to_be_bytes());
        h.update(&(text.len() as u64).to_be_bytes());
        h.update(text.as_bytes());
    }
    (!ids.is_empty()).then(|| *h.finalize().as_bytes())
}

/// Coordinates from the approved EPUB manifest. Spine and paragraph indices
/// may be zero-based. The native compiler must supply them independently of
/// any received batch. These local references never authorize a read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReaderPiece {
    pub series: u64,
    pub work: u64,
    pub edition: u64,
    pub spine_occurrence: u64,
    pub paragraph: u64,
    pub utf8_range: (u32, u32),
    pub chunker_version: u16,
}

/// Same literal constraints as Browser, with a distinct commitment so a
/// Browser capture cannot satisfy a Reader approval (or vice versa).
pub fn reader_source_digest<'a>(
    piece: &ReaderPiece, document: u64, revision: u64,
    slots: impl IntoIterator<Item = (u64, &'a str)>,
) -> Option<Digest> {
    if [piece.series, piece.work, piece.edition].contains(&0)
        || piece.utf8_range.0 >= piece.utf8_range.1 || piece.chunker_version == 0
    {
        return None;
    }
    let originals = source_digest(document, revision, slots)?;
    let mut h = blake3::Hasher::new_derive_key("harwness.app-adapter.reader-source.v1");
    for id in [piece.series, piece.work, piece.edition, piece.spine_occurrence, piece.paragraph] {
        h.update(&id.to_be_bytes());
    }
    h.update(&piece.utf8_range.0.to_be_bytes());
    h.update(&piece.utf8_range.1.to_be_bytes());
    h.update(&piece.chunker_version.to_be_bytes());
    h.update(&originals);
    Some(*h.finalize().as_bytes())
}

impl PageProjection {
    #[must_use]
    pub fn valid(&self) -> bool {
        self.document != 0 && self.revision != 0 && (1..=64).contains(&self.slot_ids.len())
            && self.slot_ids.iter().enumerate().all(|(i, id)|
                *id != 0 && !self.slot_ids[..i].contains(id))
            && ![self.originals, self.manifest, self.source_hash, self.protected_group,
                self.input, self.projection, self.route].contains(&[0; 32])
    }

    /// Check a fresh Reader capture, including the exact occurrence of a
    /// repeated spine resource and its original protected inline text slots.
    pub fn matches_reader_source<'a>(
        &self, piece: &ReaderPiece, document: u64, revision: u64,
        slots: impl IntoIterator<Item = (u64, &'a str)>,
    ) -> bool {
        if !self.valid() || document != self.document || revision != self.revision {
            return false;
        }
        let current: Vec<_> = slots.into_iter().take(65).collect();
        self.slot_ids.iter().copied().eq(current.iter().map(|s| s.0))
            && reader_source_digest(piece, document, revision, current) == Some(self.originals)
    }

    /// Use a fresh Browser snapshot from the same native visit before applying.
    pub fn matches_source<'a>(
        &self, document: u64, revision: u64,
        slots: impl IntoIterator<Item = (u64, &'a str)>,
    ) -> bool {
        if !self.valid() || document != self.document || revision != self.revision {
            return false;
        }
        let current: Vec<_> = slots.into_iter().take(65).collect();
        self.slot_ids.iter().copied().eq(current.iter().map(|s| s.0))
            && source_digest(document, revision, current) == Some(self.originals)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Literal {
    pub id: u64,
    /// Assign to the original text node as literal content only.
    pub text: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageBatch {
    pub page: PageProjection,
    pub slots: Vec<Literal>,
}

/// Leave room in the 64 KiB sealed JSON record for the job, binding,
/// recipient wrapping and ciphertext encoded as an array of decimal bytes.
/// The actual envelope still has an independent size check at publication.
pub const MAX_BATCH_JSON_BYTES: usize = 10 * 1024;

/// Count serialized bytes without making a second plaintext copy.
struct Remaining(usize);
impl std::io::Write for Remaining {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len())
            .ok_or_else(|| std::io::Error::other("page batch too large"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

impl PageBatch {
    /// Exact ordered coverage. A missing or changed slot rejects the whole batch.
    #[must_use]
    pub fn digest(&self) -> Option<Digest> {
        if !self.page.valid() || self.page.slot_ids.len() != self.slots.len() { return None; }
        let mut total = 0;
        let mut h = blake3::Hasher::new_derive_key("harwness.app-adapter.page-result.v2");
        h.update(&serde_json::to_vec(&self.page).ok()?);
        for (expected, actual) in self.page.slot_ids.iter().zip(&self.slots) {
            if actual.id != *expected || !admissible(&actual.text) { return None; }
            total += actual.text.len();
            if total > 32768 { return None; }
            h.update(&actual.id.to_be_bytes());
            h.update(&(actual.text.len() as u64).to_be_bytes());
            h.update(actual.text.as_bytes());
        }
        serde_json::to_writer(Remaining(MAX_BATCH_JSON_BYTES), self).ok()?;
        Some(*h.finalize().as_bytes())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageDelivery {
    pub version: u8,
    pub job: WorkId,
    pub binding: Digest,
    pub epoch: u64,
    pub batch: PageBatch,
    pub result_digest: Digest,
}

impl PageDelivery {
    /// Call only after authenticating the sealed envelope against its receipt.
    #[must_use]
    pub fn matches(&self, receipt: &SealedReceipt, reviewed: &PageProjection) -> bool {
        self.version == 2 && self.job == receipt.job && self.epoch != 0
            && self.epoch == receipt.epoch && self.binding != [0; 32]
            && self.binding == receipt.binding && receipt.digest != [0; 32]
            && &self.batch.page == reviewed && self.result_digest != [0; 32]
            && self.batch.digest() == Some(self.result_digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PageBatch {
        PageBatch {
            page: PageProjection {
                document: 23, revision: 3, slot_ids: vec![5, 9],
                originals: source_digest(23, 3, [(5, "A"), (9, "A")]).unwrap_or_default(),
                manifest: [1; 32], source_hash: [2; 32], protected_group: [3; 32],
                input: [4; 32], projection: [5; 32], route: [6; 32],
            },
            slots: vec![
                Literal { id: 5, text: "eins".into() },
                Literal { id: 9, text: "zwei".into() },
            ],
        }
    }

    #[test]
    fn original_nodes_must_still_match_even_for_equal_words() {
        let page = sample().page;
        assert!(page.matches_source(23, 3, [(5, "A"), (9, "A")]));
        assert!(!page.matches_source(23, 3, [(9, "A"), (5, "A")]));
        assert!(!page.matches_source(23, 3, [(5, "A"), (9, "B")]));
        assert!(!page.matches_source(23, 4, [(5, "A"), (9, "A")]));
        assert!(!page.matches_source(24, 3, [(5, "A"), (9, "A")]));
    }

    #[test]
    fn reader_receipt_cannot_move_between_editions_or_repeated_spine_items() {
        let mut batch = sample();
        let browser = batch.digest();
        let piece = ReaderPiece {
            series: 3, work: 1, edition: 2, spine_occurrence: 0, paragraph: 0,
            utf8_range: (0, 2), chunker_version: 1,
        };
        let slots = [(5, "A"), (9, "A")];
        assert!(!batch.page.matches_reader_source(&piece, 23, 3, slots));
        batch.page.originals = reader_source_digest(&piece, 23, 3, slots).unwrap_or_default();
        assert!(batch.page.matches_reader_source(&piece, 23, 3, slots));
        assert!(!batch.page.matches_source(23, 3, slots));
        assert!(!batch.page.matches_reader_source(&piece, 23, 3, [(9, "A"), (5, "A")]));
        assert!(!batch.page.matches_reader_source(&piece, 23, 3, [(5, "B"), (9, "A")]));
        assert!(batch.digest().is_some() && batch.digest() != browser);
        for stale in [
            ReaderPiece { series: 4, ..piece }, ReaderPiece { work: 2, ..piece },
            ReaderPiece { edition: 3, ..piece }, ReaderPiece { spine_occurrence: 1, ..piece },
            ReaderPiece { paragraph: 1, ..piece }, ReaderPiece { utf8_range: (2, 4), ..piece },
            ReaderPiece { chunker_version: 2, ..piece },
        ] {
            assert!(!batch.page.matches_reader_source(&stale, 23, 3, slots));
        }
        assert!(reader_source_digest(
            &ReaderPiece { utf8_range: (2, 2), ..piece }, 23, 3, slots,
        ).is_none());
    }

    #[test]
    fn no_partial_duplicate_or_reordered_application() {
        let mut batch = sample();
        assert!(batch.digest().is_some());
        batch.slots.swap(0, 1);
        assert!(batch.digest().is_none());
        batch.slots[0].id = 5;
        assert!(batch.digest().is_none());
        batch.slots.truncate(1);
        assert!(batch.digest().is_none());
        let mut batch = sample();
        batch.slots[0].text = "x".repeat(4097);
        assert!(batch.digest().is_none());
    }

    #[test]
    fn serialized_limit_counts_escaping_and_unicode_bytes() {
        let mut batch = sample();
        batch.slots[0].text = "文".repeat(1000);
        assert!(batch.digest().is_some());
        for escaped in ['"', '\\', '\n', '\t'] {
            for slot in &mut batch.slots {
                slot.text = format!("x{}", escaped.to_string().repeat(4095));
            }
            assert!(batch.digest().is_none());
        }
        batch.page.slot_ids = (1..=8).collect();
        batch.slots = (1..=8).map(|id| Literal { id, text: "x".repeat(4096) }).collect();
        assert!(batch.digest().is_none());
    }

    #[test]
    fn settled_result_is_bound_to_the_reviewed_route_and_projection() {
        let batch = sample();
        let reviewed = batch.page.clone();
        let receipt = SealedReceipt {
            job: WorkId::new(), binding: [7; 32], epoch: 2, digest: [8; 32],
        };
        let mut body = PageDelivery {
            version: 2, job: receipt.job.clone(), binding: receipt.binding, epoch: 2,
            result_digest: batch.digest().unwrap_or_default(), batch,
        };
        assert!(body.matches(&receipt, &reviewed));
        body.batch.slots[0].text.push('!');
        assert!(!body.matches(&receipt, &reviewed));
        body.batch.page.route = [9; 32];
        body.result_digest = body.batch.digest().unwrap_or_default();
        assert!(!body.matches(&receipt, &reviewed));
    }
}
