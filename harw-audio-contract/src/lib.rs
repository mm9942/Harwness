#![forbid(unsafe_code)]
//! Private dictation values. The optional host module uses the owner's JobStore.
use harw_job_core::{JobKind, WorkId};
use harw_types::ContentDigest;
use std::ops::Range;

pub mod terms;
#[cfg(feature = "host")]
pub mod host;
use zeroize::Zeroizing;

/// Caller drops the entire capture on any error or cancellation.
pub struct Capture {
    pcm: Zeroizing<Vec<u8>>,
    peak: u16,
    window: usize,
    failed: bool,
}

impl Capture {
    pub fn open() -> Option<Self> {
        let mut pcm = Vec::new();
        pcm.try_reserve_exact(MAX_FRAMES as usize * 2).ok()?;
        Some(Self { pcm: Zeroizing::new(pcm), peak: 0, window: 0, failed: false })
    }

    /// Synchronous, ordered 20 ms or shorter copied chunk.
    pub fn push(&mut self, offset: u32, chunk: &[u8]) -> Result<Option<u8>, Gap> {
        if self.failed || chunk.is_empty() || chunk.len() > 640 || chunk.len() % 2 != 0
            || self.pcm.len() / 2 != offset as usize
            || self.pcm.len() + chunk.len() > MAX_FRAMES as usize * 2
        { self.failed = true; self.pcm.as_mut_slice().fill(0); self.pcm.clear(); return Err(Gap); }
        self.pcm.extend_from_slice(chunk);
        let mut value = None;
        for pair in chunk.chunks_exact(2) {
            self.peak = self.peak.max(i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs());
            self.window += 1;
            if self.window == 1600 {
                value = Some((u32::from(self.peak) * 255 / 32768) as u8);
                self.window = 0;
                self.peak = 0;
            }
        }
        Ok(value)
    }

    pub fn finish(self, frames: u32) -> Option<Source> {
        if self.failed { return None; }
        let clip = Clip::from_pcm(&self.pcm)?;
        (clip.frames == frames).then_some(Source { clip, pcm: self.pcm })
    }
}

#[derive(Debug)]
pub struct Gap;

pub struct Source {
    clip: Clip,
    pcm: Zeroizing<Vec<u8>>,
}

impl Source {
    pub fn clip(&self) -> &Clip { &self.clip }
    pub fn byte_len(&self) -> usize { self.pcm.len() }
    #[cfg(feature = "host")]
    fn bytes(&self) -> &[u8] { &self.pcm }
}


pub fn kind() -> JobKind {
    JobKind::Custom("audio.transcribe.v1".into())
}

pub const RATE: u32 = 16_000;
pub const MAX_FRAMES: u32 = RATE * 120;
pub const MAX_TEXT: usize = 16_384;
pub const MAX_TERM: usize = 96;

pub struct Clip {
    hash: ContentDigest,
    frames: u32,
}

impl Clip {
    /// Mono signed PCM16LE at RATE. Format negotiation belongs to capture.
    pub fn from_pcm(pcm: &[u8]) -> Option<Self> {
        if pcm.is_empty() || pcm.len() % 2 != 0 || pcm.len() > MAX_FRAMES as usize * 2 {
            return None;
        }
        Some(Self { hash: ContentDigest::of(pcm), frames: (pcm.len() / 2) as u32 })
    }

    pub fn digest(&self) -> ContentDigest { self.hash }
    pub fn frames(&self) -> u32 { self.frames }
}

/// One 100 ms peak, or the last short bucket. No sample history.
pub fn meter(samples: &[i16]) -> Option<u8> {
    if samples.len() > RATE as usize / 10 { return None; }
    let peak = samples.iter().map(|s| s.unsigned_abs()).max()?;
    Some((u32::from(peak) * 255 / 32768) as u8)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Intent { Edit, Send }

/// Derived only by the owner from a pinned, live admission.
#[derive(PartialEq, Eq)]
pub struct Fence {
    pub job: WorkId,
    pub binding: ContentDigest,
    pub visit: u64,
    pub draft_rev: u64,
    pub lease_epoch: u64,
}

pub struct Pending {
    fence: Fence,
    intent: Intent,
    seq: u64,
}

impl Pending {
    pub fn new(fence: Fence, intent: Intent) -> Self {
        Self { fence, intent, seq: 0 }
    }

    /// Check only after authenticating the event and checking the live lease.
    pub fn partial(&mut self, live: &Fence, seq: u64, text: &str) -> bool {
        if live != &self.fence || seq <= self.seq || !valid_text(text) { return false; }
        self.seq = seq;
        true
    }

    /// Consume once, after receipt verification. Send still needs UIA admission.
    pub fn finish(self, live: &Fence, seq: u64, text: &str) -> Option<Intent> {
        (live == &self.fence && seq > self.seq && valid_text(text)).then_some(self.intent)
    }

    pub fn cancel(self) {}
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_TEXT && !text.trim().is_empty()
        && !text.chars().any(|c| c.is_control() && c != '\n')
}

/// All ranges are half-open. Frames are exact coordinates of the selected
/// segment, not a claim that the recognizer knows exact word boundaries.
pub struct Segment {
    pub frames: Range<u32>,
    pub bytes: Range<usize>,
}

#[derive(PartialEq, Eq)]
pub struct Collection {
    pub partition: ContentDigest,
    pub epoch: u64,
    pub enabled: bool,
}

pub struct Selection<'a> {
    collection: &'a Collection,
    clip: &'a Clip,
    transcript_hash: ContentDigest,
    segment: &'a Segment,
    bytes: Range<usize>,
    before: &'a str,
    after: &'a str,
}

fn term(s: &str) -> bool {
    s.len() <= MAX_TERM && !s.trim().is_empty() && !s.chars().any(char::is_control)
}

/// Pure validation inside the consent owner's transaction. No authorization
/// or persistence here. Caller supplies a verified final and reviewed edit.
pub fn select<'a>(
    captured: &Collection, current: &'a Collection, clip: &'a Clip,
    final_text: &'a str, segment: &'a Segment, bytes: Range<usize>, after: &'a str,
) -> Option<Selection<'a>> {
    if captured.epoch == 0 || !captured.enabled || captured != current || !valid_text(final_text)
        || segment.frames.is_empty() || segment.frames.end > clip.frames
        || segment.bytes.is_empty() || final_text.get(segment.bytes.clone()).is_none()
        || bytes.start < segment.bytes.start || bytes.end > segment.bytes.end
    { return None; }
    let before = final_text.get(bytes.clone())?;
    if !term(before) || !term(after) || before == after { return None; }
    Some(Selection {
        collection: current, clip, transcript_hash: ContentDigest::of(final_text.as_bytes()),
        segment, bytes, before, after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_chunks_produce_one_peak_and_gap_is_rejected() {
        let mut c = Capture::open().unwrap();
        for n in 0..5 {
            assert_eq!(c.push(n * 320, &[0; 640]).unwrap(), (n == 4).then_some(0));
        }
        assert!(c.push(1601, &[0, 0]).is_err());
        assert!(c.finish(1600).is_none());
    }

    #[test]
    fn rejects_empty_odd_or_oversized_pcm() {
        for pcm in [&[][..], &[1][..], &vec![0; MAX_FRAMES as usize * 2 + 2][..]] {
            assert!(Clip::from_pcm(pcm).is_none());
        }
    }

    #[test]
    fn digest_covers_the_exact_bytes() {
        let c = Clip::from_pcm(&[0, 1]).unwrap();
        assert_eq!(c.frames(), 1);
        assert_eq!(c.digest(), ContentDigest::of(&[0, 1]));
        assert_ne!(c.digest(), ContentDigest::of(&[1, 0]));
    }

    #[test]
    fn peak_handles_signed_minimum_and_bounds() {
        assert_eq!(meter(&[i16::MIN]), Some(255));
        assert_eq!(meter(&[0; 1600]), Some(0));
        assert_eq!(meter(&[0; 1601]), None);
        assert_eq!(meter(&[]), None);
    }

    fn fence(rev: u64) -> Fence {
        Fence { job: WorkId::try_from("speech-1").unwrap(),
            binding: ContentDigest::of(b"review"), visit: 1, draft_rev: rev, lease_epoch: 1 }
    }

    #[test]
    fn stale_partials_and_changed_draft_cannot_send() {
        let mut p = Pending::new(fence(1), Intent::Send);
        assert!(p.partial(&fence(1), 2, "Hallo"));
        assert!(!p.partial(&fence(1), 2, "old"));
        assert!(p.finish(&fence(2), 3, "Hallo").is_none());
    }

    #[test]
    fn blank_final_and_replaced_lease_fail_closed() {
        let p = || Pending::new(fence(1), Intent::Send);
        assert!(p().finish(&fence(1), 1, " ").is_none());
        let mut live = fence(1);
        live.lease_epoch += 1;
        assert!(p().finish(&live, 1, "Text").is_none());
        assert!(matches!(p().finish(&fence(1), 1, "Text"), Some(Intent::Send)));
    }

    fn eligible(on: bool, epoch: u64, user: u8, span: Range<usize>, n: u32) -> bool {
        let c = Clip::from_pcm(&[1, 0]).unwrap();
        let grant = |enabled, epoch, id| Collection {
            enabled, epoch, partition: ContentDigest::of(&[id]),
        };
        let seg = Segment { frames: 0..n, bytes: 0..4 };
        select(&grant(on, 1, 1), &grant(on, epoch, user), &c,
               "Öla", &seg, span, "Ola").is_some()
    }

    #[test]
    fn consent_is_partitioned_and_revocation_survives_reenable() {
        assert!(!eligible(false, 1, 1, 0..4, 1));
        assert!(!eligible(true, 2, 1, 0..4, 1));
        assert!(!eligible(true, 1, 2, 0..4, 1));
    }

    #[test]
    fn correction_requires_utf8_boundaries_and_contained_frames() {
        assert!(eligible(true, 1, 1, 0..4, 1));
        assert!(!eligible(true, 1, 1, 1..4, 1));
        assert!(!eligible(true, 1, 1, 0..4, 2));
        assert!(!eligible(true, 1, 1, 0..4, 0));
    }
}
