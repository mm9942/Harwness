//! Candidate source for an explicit foreground Browser translation.
//!
//! Only the loaded compiler's literal slots are supplied. This is data for a
//! future independently authenticated, recipient-encrypted owner intake; it
//! does not add an RPC, allow navigation, grant a job, or authorize model use.
//! Decode only after transport authentication and private-profile/consent
//! checks. Keep the candidate in owner scope; never log/retain plaintext.

use super::literal_translation::valid_locale;
use super::{Digest, Literal, MAX_BATCH_JSON_BYTES, source_digest};
use serde::{Deserialize, Serialize};

pub const MAX_OFFER_BYTES: usize = MAX_BATCH_JSON_BYTES;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    document: u64,
    revision: u64,
    target_locale: String,
    slots: Vec<Literal>,
}

/// Exact, bounded, ordered literal source. No public deserializer or fields
/// that could represent owner authority, model route, URL or DOM selector.
pub struct BrowserSourceOffer {
    wire: Wire,
    originals: Digest,
    commitment: Digest,
}

impl BrowserSourceOffer {
    pub fn capture<'a>(
        document: u64,
        revision: u64,
        target_locale: &str,
        slots: impl IntoIterator<Item = (u64, &'a str)>,
    ) -> Option<Self> {
        let values: Vec<_> = slots.into_iter().take(65).collect();
        // Validate lengths and IDs before copying source text.
        source_digest(document, revision, values.iter().copied())?;
        if !target_is_language(target_locale) {
            return None;
        }
        Self::validate(Wire {
            version: 1,
            document,
            revision,
            target_locale: target_locale.into(),
            slots: values
                .into_iter()
                .map(|(id, text)| Literal {
                    id,
                    text: text.into(),
                })
                .collect(),
        })
    }

    fn validate(wire: Wire) -> Option<Self> {
        if wire.version != 1 || !target_is_language(&wire.target_locale) {
            return None;
        }
        let originals = source_digest(
            wire.document,
            wire.revision,
            wire.slots.iter().map(|slot| (slot.id, slot.text.as_str())),
        )?;
        let mut bytes = Vec::new();
        // The serialized cap accounts for Unicode and JSON escapes, not
        // just source strings. Never produce an oversized transport body.
        serde_json::to_writer(super::Remaining(MAX_OFFER_BYTES), &wire).ok()?;
        serde_json::to_writer(&mut bytes, &wire).ok()?;
        let commitment = blake3::derive_key("harwness.app-adapter.browser-offer.v1", &bytes);
        Some(Self {
            wire,
            originals,
            commitment,
        })
    }

    // Only the independently authenticated outer transport may supply the
    // expected commitment. Digest agreement alone never authenticates sender.
    pub fn decode(bytes: &[u8], expected: Digest) -> Option<Self> {
        if bytes.len() > MAX_OFFER_BYTES || expected == [0; 32] {
            return None;
        }
        let candidate = Self::validate(serde_json::from_slice(bytes).ok()?)?;
        (candidate.commitment == expected).then_some(candidate)
    }

    /// Sensitive plaintext: caller must encrypt to the reviewed owner before
    /// transmission; source language detection occurs at translation time.
    pub fn encode(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.wire)
            .ok()
            .filter(|data| data.len() <= MAX_OFFER_BYTES)
    }

    pub fn commitment(&self) -> Digest {
        self.commitment
    }
    pub fn originals(&self) -> Digest {
        self.originals
    }
    pub fn document(&self) -> u64 {
        self.wire.document
    }
    pub fn revision(&self) -> u64 {
        self.wire.revision
    }
    pub fn target_locale(&self) -> &str {
        &self.wire.target_locale
    }
    pub fn slots(&self) -> &[Literal] {
        &self.wire.slots
    }

    /// Transfer the sensitive literal data into the owner-local adapter
    /// without making a second copy. Does not grant execution authority.
    pub fn into_slots(self) -> Vec<Literal> {
        self.wire.slots
    }


    /// Recheck live literals after review. Does not prove a native capture
    /// actually occurred or that a user granted disclosure.
    pub fn matches_source<'a>(
        &self,
        document: u64,
        revision: u64,
        slots: impl IntoIterator<Item = (u64, &'a str)>,
    ) -> bool {
        if document != self.document() || revision != self.revision() {
            return false;
        }
        let values: Vec<_> = slots.into_iter().take(65).collect();
        self.wire
            .slots
            .iter()
            .map(|slot| slot.id)
            .eq(values.iter().map(|slot| slot.0))
            && source_digest(document, revision, values) == Some(self.originals)
    }
}

fn target_is_language(locale: &str) -> bool {
    valid_locale(locale)
        && locale.split('-').next().is_some_and(|primary| {
            !primary.eq_ignore_ascii_case("und") && !primary.eq_ignore_ascii_case("auto")
        })
}
