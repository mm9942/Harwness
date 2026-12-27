//! Pure comparison helper for the private owner adapter. No wire types.
//! The caller supplies independent verified observations inside the owner CAS.
use harw_types::ContentDigest as Digest;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct Base {
    // Includes instance, owner epoch, session incarnation and exact audience.
    pub(in super::super) scope: Digest,
    // Includes grants, routes, config, withholding, deletion and cancel epochs.
    pub(in super::super) policy: Digest,
    pub(in super::super) generation: u64,
    pub(in super::super) previous_covered: u64,
    // Exclusive position in the filtered TurnItem stream.
    pub(in super::super) covered: u64,
    pub(in super::super) prefix: Digest,
    // Ordered source IDs, spans, revisions, witnesses and summarizer version.
    pub(in super::super) evidence: Digest,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct Candidate {
    pub(in super::super) base: Base,
    // Owner binding of WorkId, winning lease epoch and attempt commitment.
    pub(in super::super) attempt: Digest,
    // Digest of the exact validated UTF-8 summary body inside the sealed stage.
    pub(in super::super) body: Digest,
}

pub(in super::super) struct Current {
    pub(in super::super) observed: Base,
    pub(in super::super) completed: Option<Candidate>,
    pub(in super::super) closed_items: u64,
    pub(in super::super) now: i64,
    pub(in super::super) expires: i64,
    pub(in super::super) byte_limit: usize,
    pub(in super::super) token_limit: u64,
    // Measure both complete prompt projections with identical tokenizer and framing.
    pub(in super::super) prefix_bytes: usize,
    pub(in super::super) prefix_tokens: u64,
    pub(in super::super) replacement_bytes: usize,
    pub(in super::super) replacement_tokens: u64,
}

pub(in super::super) fn next_generation(
    staged: &Candidate,
    live: &Current,
    verified_body: &[u8],
    measured_tokens: u64,
) -> Option<u64> {
    let base = staged.base;
    if live.completed.as_ref() != Some(staged)
        || live.observed != base
        || live.now >= live.expires
        || base.covered <= base.previous_covered
        || base.covered > live.closed_items
        || verified_body.is_empty()
        || verified_body.len() > live.byte_limit.min(8192)
        || measured_tokens == 0
        || measured_tokens > live.token_limit.min(1024)
        || live.replacement_bytes < verified_body.len()
        || live.replacement_tokens == 0
        || live.replacement_bytes >= live.prefix_bytes
        || live.replacement_tokens >= live.prefix_tokens
        || live.replacement_bytes > live.byte_limit.min(8192)
        || live.replacement_tokens > live.token_limit.min(1024)
        || Digest::of(verified_body) != staged.body
    {
        return None;
    }
    base.generation.checked_add(1)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn fixture() -> (Candidate, Current) {
        let base = Base {
            scope: Digest::of(b"instance/a"),
            policy: Digest::of(b"policy/1"),
            generation: 4, previous_covered: 2, covered: 6,
            prefix: Digest::of(b"items/0..6"),
            evidence: Digest::of(b"sources/1"),
        };
        let c = Candidate {
            base, attempt: Digest::of(b"work/7/epoch/2"),
            body: Digest::of(b"summary"),
        };
        (c, Current {
            observed: base, completed: Some(c), closed_items: 6,
            now: 1, expires: 2, byte_limit: 64, token_limit: 8,
            prefix_bytes: 120, prefix_tokens: 40, replacement_bytes: 12, replacement_tokens: 4,
        })
    }

    #[test]
    fn suffix_append_preserves_prefix_and_replay_loses() {
        let (c, mut live) = fixture();
        live.closed_items = 11;
        assert_eq!(next_generation(&c, &live, b"summary", 2), Some(5));
        live.observed.generation = 5;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
    }

    #[test]
    fn changed_input_or_authority_fails_closed() {
        let (c, mut live) = fixture();
        let b = c.base;
        let other = Digest::of(b"changed");
        for changed in [
            Base { scope: other, ..b }, Base { policy: other, ..b },
            Base { prefix: other, ..b }, Base { evidence: other, ..b },
        ] {
            live.observed = changed;
            assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        }
    }

    #[test]
    fn only_a_settled_winner_before_expiry() {
        let (c, mut live) = fixture();
        live.completed = None;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        live.completed = Some(Candidate { attempt: Digest::of(b"old"), ..c });
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        live.completed = Some(c);
        live.now = live.expires;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
    }

    #[test]
    fn reject_invalid_output_and_unfinished_turn() {
        let (c, mut live) = fixture();
        assert_eq!(next_generation(&c, &live, b"tamper", 2), None);
        assert_eq!(next_generation(&c, &live, b"summary", 9), None);
        live.byte_limit = 6;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        live.byte_limit = 64;
        live.closed_items = 5;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
    }

    #[test]
    fn reject_expanded_prompt_even_when_body_fits() {
        let (c, mut live) = fixture();
        live.prefix_tokens = live.replacement_tokens;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        live.prefix_tokens = 20;
        live.prefix_bytes = live.replacement_bytes;
        assert_eq!(next_generation(&c, &live, b"summary", 2), None);
    }

    #[test]
    fn no_regression_or_wrap() {
        let (mut c, mut live) = fixture();
        for bad in [Base { covered: 2, ..c.base },
                    Base { generation: u64::MAX, ..c.base }] {
            c.base = bad;
            live.observed = bad;
            live.completed = Some(c);
            assert_eq!(next_generation(&c, &live, b"summary", 2), None);
        }
    }
}
