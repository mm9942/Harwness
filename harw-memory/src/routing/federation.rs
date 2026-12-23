//! Bounded selectors and the final data-only projection for federated recall.
//! This layer cannot open a store. Authority must be evaluated before a hit
//! is loaded, including for repeated or equal-valued records.

use std::{collections::BTreeSet, num::NonZeroU64};

use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::MemoryStorageScope;
use crate::FactStore;

pub const MAX_SELECTION: usize = 8;

/// These two components are scoped to a trusted mount. Neither is a path.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordSelector {
    pub space: String,
    pub fact: String,
}

impl RecordSelector {
    #[must_use]
    pub fn valid(&self) -> bool {
        FactStore::is_valid_name(&self.space) && FactStore::is_valid_name(&self.fact)
    }

    /// Parse only exact selectors. Duplicates are removed stably, after
    /// checking the raw count so repetition cannot evade the request limit.
    #[must_use]
    pub fn selection(request: &str) -> Option<Vec<Self>> {
        let mut selected = Vec::new();
        for (index, item) in request.split(',').enumerate() {
            if index >= MAX_SELECTION {
                return None;
            }
            let (space, fact) = item.split_once(':')?;
            let selector = Self {
                space: space.to_owned(),
                fact: fact.to_owned(),
            };
            if !selector.valid() {
                return None;
            }
            if !selected.contains(&selector) {
                selected.push(selector);
            }
        }
        Some(selected)
    }
}

/// One record revision that the owner released for one background work. It
/// names the record and never holds its text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRecordRef {
    pub space: String,
    pub fact: String,
    pub revision: NonZeroU64,
    pub digest: ContentDigest,
    pub grant_revision: NonZeroU64,
    pub expires_at: Timestamp,
}

impl WorkRecordRef {
    #[must_use]
    pub fn selector(&self) -> RecordSelector {
        RecordSelector {
            space: self.space.clone(),
            fact: self.fact.clone(),
        }
    }

    /// Between one and [`MAX_SELECTION`] valid and distinct records.
    #[must_use]
    pub fn valid_set(records: &[Self]) -> bool {
        let mut seen = BTreeSet::new();
        (1..=MAX_SELECTION).contains(&records.len())
            && records.iter().all(|record| {
                let selector = record.selector();
                selector.valid() && seen.insert(selector)
            })
    }
}

/// A verified hit retains local identity and source digest. Only the
/// explicitly disclosable label, revision, time and text reach the model.
pub struct AuthorizedEvidence {
    pub scope: MemoryStorageScope,
    pub namespace: String,
    pub storage_node: String,
    pub selector: RecordSelector,
    pub revision: NonZeroU64,
    pub updated: Timestamp,
    pub digest: ContentDigest,
    pub body: String,
}

/// Create one complete evidence set. No source is silently dropped to fit
/// the budget. Equal text from distinct sources retains both attributions.
/// Device-only and private spaces never enter the hosted transcript path.
///
/// `partial` marks a set that a search chose while part of its allowed sources
/// could not be searched or shown. An exact selection is never partial and
/// stays a bare array.
#[must_use]
pub fn hosted_projection(
    namespace: &str,
    storage_node: &str,
    evidence: &[AuthorizedEvidence],
    max_bytes: usize,
    partial: bool,
) -> Option<String> {
    if namespace.trim().is_empty()
        || storage_node.trim().is_empty()
        || !(1..=MAX_SELECTION).contains(&evidence.len())
    {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut records = Vec::with_capacity(evidence.len());
    for hit in evidence {
        let source = match hit.scope {
            MemoryStorageScope::PersonalCloud => "personal",
            MemoryStorageScope::Shared => "shared",
            MemoryStorageScope::LegacyFacts(crate::FactScope::Project) => "project",
            MemoryStorageScope::LegacyFacts(crate::FactScope::Global) => "profile",
            _ => return None,
        };
        if hit.namespace != namespace
            || hit.storage_node != storage_node
            || !hit.selector.valid()
            || !seen.insert(&hit.selector)
            || hit.body.trim().is_empty()
            || hit.body.len() > max_bytes
            || hit.digest != ContentDigest::of(hit.body.as_bytes())
        {
            return None;
        }
        records.push(serde_json::json!({
            "source": source,
            "space": hit.selector.space,
            "fact": hit.selector.fact,
            "revision": hit.revision,
            "updated": hit.updated,
            "text": hit.body,
        }));
    }
    let rendered = if partial {
        serde_json::to_string(&serde_json::json!({"coverage": "partial", "entries": records}))
    } else {
        serde_json::to_string(&records)
    }
    .ok()?;
    (rendered.len() <= max_bytes).then_some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(space: &str, body: &str) -> AuthorizedEvidence {
        AuthorizedEvidence {
            scope: MemoryStorageScope::PersonalCloud,
            namespace: "one-instance".into(),
            storage_node: "node".into(),
            selector: RecordSelector {
                space: space.into(),
                fact: "coffee".into(),
            },
            revision: NonZeroU64::MIN,
            updated: Timestamp::UNIX_EPOCH,
            digest: ContentDigest::of(body.as_bytes()),
            body: body.into(),
        }
    }

    fn work(space: &str, fact: &str) -> WorkRecordRef {
        WorkRecordRef {
            space: space.into(),
            fact: fact.into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"text"),
            grant_revision: NonZeroU64::MIN,
            expires_at: Timestamp::MAX,
        }
    }

    #[test]
    fn a_work_set_is_bounded_distinct_and_exactly_named() {
        let named = |count: usize| -> Vec<WorkRecordRef> {
            (0..count)
                .map(|index| work("a", &format!("fact-{index}")))
                .collect()
        };
        assert!(!WorkRecordRef::valid_set(&[]));
        assert!(WorkRecordRef::valid_set(&named(1)));
        assert!(WorkRecordRef::valid_set(&named(MAX_SELECTION)));
        assert!(!WorkRecordRef::valid_set(&named(MAX_SELECTION + 1)));
        // Another revision of the same record is no further record.
        let mut later = work("a", "x");
        later.revision = NonZeroU64::MAX;
        assert!(!WorkRecordRef::valid_set(&[work("a", "x"), later]));
        assert!(WorkRecordRef::valid_set(&[work("a", "x"), work("b", "x")]));
        for (space, fact) in [("", "x"), ("a", "../x"), ("A", "x"), ("a", "")] {
            assert!(!WorkRecordRef::valid_set(&[work(space, fact)]));
        }
    }

    #[test]
    fn a_work_record_keeps_an_open_end_and_refuses_an_unknown_field() {
        let record = work("a", "x");
        let value = serde_json::to_value(&record).unwrap_or_default();
        assert_eq!(
            serde_json::from_value::<WorkRecordRef>(value.clone()).ok(),
            Some(record)
        );
        let mut extended = value;
        extended["text"] = serde_json::json!("yes");
        assert!(serde_json::from_value::<WorkRecordRef>(extended).is_err());
    }

    #[test]
    fn exact_selectors_deduplicate_without_aliases_or_unbounded_input() {
        let valid = RecordSelector::selection("a:x,b:x,a:x");
        assert!(valid.is_some_and(|s| s.len() == 2 && s[0].space == "a" && s[1].space == "b"));
        for invalid in [
            "",
            "a",
            "a:",
            "a:../x",
            ":x",
            "a:x,",
            "a:x:1",
            "a:x, b:y",
            "a:*",
            "A:x",
            "a:x,a:x,a:x,a:x,a:x,a:x,a:x,a:x,a:x",
        ] {
            assert!(RecordSelector::selection(invalid).is_none());
        }
    }

    #[test]
    fn hosted_projection_preserves_provenance_and_refuses_partial_or_private_input() {
        let mut hits = [hit("a", "yes"), hit("b", "no")];
        let render = |hits: &[AuthorizedEvidence], cap| {
            hosted_projection("one-instance", "node", hits, cap, false)
        };
        assert!(
            render(&hits, 4096).is_some_and(|s| s.contains(r#""space":"a""#)
                && s.contains(r#""space":"b""#)
                && !s.contains("one-instance"))
        );
        assert!(render(&hits, 10).is_none());
        hits[1].namespace = "other".into();
        assert!(render(&hits, 4096).is_none());
        hits[1] = hit("a", "other revision");
        assert!(render(&hits, 4096).is_none());
        for scope in [
            MemoryStorageScope::DeviceLocal,
            MemoryStorageScope::PrivateLocal,
        ] {
            hits[1] = hit("b", "no");
            hits[1].scope = scope;
            assert!(render(&hits, 4096).is_none());
        }
        hits[1] = hit("b", "yes");
        hits[1].body.push('!');
        assert!(render(&hits, 4096).is_none());
    }

    #[test]
    fn a_partial_set_is_marked_and_an_exact_one_keeps_its_form() {
        let hits = [hit("a", "yes"), hit("b", "no")];
        let render = |hits: &[AuthorizedEvidence], cap, partial| {
            hosted_projection("one-instance", "node", hits, cap, partial)
        };
        let exact = render(&hits, 4096, false).unwrap_or_default();
        assert!(exact.starts_with("[{") && exact.ends_with("}]"));
        assert!(!exact.contains("coverage"));
        let marked = render(&hits, 4096, true).unwrap_or_default();
        assert!(marked.contains(r#""coverage":"partial""#));
        assert!(marked.contains(r#""space":"a""#) && marked.contains(r#""space":"b""#));
        // The limit covers the marker too.
        assert!(render(&hits, exact.len(), false).is_some());
        assert!(render(&hits, exact.len(), true).is_none());
        for partial in [false, true] {
            assert!(render(&[], 4096, partial).is_none());
        }
    }
}
