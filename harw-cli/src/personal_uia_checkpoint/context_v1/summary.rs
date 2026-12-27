//! Extract whole released blocks, as Data only. No raw material in JobStore.
use harw_types::ContentDigest;
use std::ops::Range;

pub(in super::super) struct ClosedBlock<'a> {
    pub(in super::super) text: &'a str,
    pub(in super::super) digest: ContentDigest,
}

pub(in super::super) struct Coverage {
    pub(in super::super) input_index: usize,
    pub(in super::super) digest: ContentDigest,
    pub(in super::super) body_bytes: Range<usize>,
}

pub(in super::super) struct DerivedDataSummary {
    pub(in super::super) body: String,
    pub(in super::super) retained: Vec<Coverage>,
    pub(in super::super) omitted_blocks: usize,
    pub(in super::super) body_tokens: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum Error { Invalid, Cancelled, Unmeasurable, NoFit }

// Blocks must be pre-rendered, role-labelled and escaped by the owner.
// Source order is authoritative. Count the complete body including separators.
pub(in super::super) fn summarize(
    blocks: &[ClosedBlock<'_>], byte_budget: usize, token_budget: usize,
    estimate: impl Fn(&str) -> Option<usize>, cancelled: impl Fn() -> bool,
) -> Result<DerivedDataSummary, Error> {
    if blocks.is_empty() || blocks.len() > 16
        || !(1..=8192).contains(&byte_budget)
        || !(1..=1024).contains(&token_budget)
    { return Err(Error::Invalid); }
    let mut remaining = 128 * 1024;
    for block in blocks {
        if cancelled() { return Err(Error::Cancelled); }
        let bytes = block.text.len();
        if bytes > remaining || block.text.trim().is_empty()
            || ContentDigest::of(block.text.as_bytes()) != block.digest
        { return Err(Error::Invalid); }
        remaining -= bytes;
    }

    let input_bytes = 128 * 1024 - remaining;
    let mut body = String::new();
    let mut retained = Vec::new();
    let mut body_tokens = 0;
    for (input_index, block) in blocks.iter().enumerate() {
        if cancelled() { return Err(Error::Cancelled); }
        let before = body.len();
        let separator = if before == 0 { "" } else { "\n\n" };
        let start = before + separator.len();
        if start + block.text.len() > byte_budget { continue; }
        body.push_str(separator);
        body.push_str(block.text);
        let measured = estimate(&body);
        if cancelled() { return Err(Error::Cancelled); }
        let tokens = measured.filter(|&n| n > 0).ok_or(Error::Unmeasurable)?;
        if tokens > token_budget {
            body.truncate(before);
            continue;
        }
        retained.push(Coverage { input_index, digest: block.digest, body_bytes: start..body.len() });
        body_tokens = tokens;
    }

    if cancelled() { return Err(Error::Cancelled); }
    if retained.is_empty() || body.len() >= input_bytes { return Err(Error::NoFit); }
    let omitted_blocks = blocks.len() - retained.len();
    Ok(DerivedDataSummary { body, retained, omitted_blocks, body_tokens })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn block(text: &str) -> ClosedBlock<'_> {
        ClosedBlock { text, digest: ContentDigest::of(text.as_bytes()) }
    }

    #[test]
    fn exact_budget_preserves_source_order() -> Result<(), Error> {
        let blocks = [block("one"), block("two"), block("end")];
        let s = summarize(&blocks, 8, 8, |body| {
            Some(body.len() + usize::from(body == "one\n\ntwo"))
        }, || false)?;
        assert_eq!(s.body, "one\n\nend");
        assert_eq!((s.omitted_blocks, s.body_tokens), (1, 8));
        let end = s.retained.get(1).ok_or(Error::Invalid)?;
        assert_eq!(end.input_index, 2);
        assert!(end.digest == ContentDigest::of(b"end"));
        assert_eq!(end.body_bytes, 5..8);
        Ok(())
    }

    #[test]
    fn unchanged_copy_is_not_compaction() {
        let r = summarize(&[block("one")], 8, 8, |s| Some(s.len()), || false);
        assert!(matches!(r, Err(Error::NoFit)));
    }

    #[test]
    fn cancellation_during_measurement_discards_output() {
        let stopped = Cell::new(false);
        let result = summarize(&[block("one")], 8, 8, |body| {
            stopped.set(true);
            Some(body.len())
        }, || stopped.get());
        assert!(matches!(result, Err(Error::Cancelled)));
    }
}
