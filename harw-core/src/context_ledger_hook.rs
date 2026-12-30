//! Schreibt den Kontext-Ledger eines Turns (siehe `harw-context-ledger`).
//!
//! Läuft in `build_request` nach der Montage: jedes gesammelte Fragment ist
//! entweder angeboten oder (laut [`ContextAssembly`]) ausgelassen. Es werden
//! nur Label, Anbieter, Vertrauensklasse und Größen aufgezeichnet — nie der
//! Inhalt.

use std::collections::HashSet;

use harw_context::Fragment;
use harw_context_ledger::{LedgerEntry, LedgerKind, LedgerSink};

use crate::context_budget::ContextAssembly;

/// Label, Anbieter, Vertrauensklasse (Text), Bytes und Tokens eines Fragments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FragmentFacts {
    label: String,
    section: String,
    provider: String,
    namespace: String,
    produced_at: jiff::Timestamp,
    trust: &'static str,
    stability: harw_context::Stability,
    digest: harw_types::ContentDigest,
    bytes: u64,
    tokens: u32,
}

impl FragmentFacts {
    /// Compare source and content identity, not cost (the assembler may raise
    /// it to a rendered-size floor). Digests are used only in-memory.
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.label == other.label
            && self.section == other.section
            && self.provider == other.provider
            && self.namespace == other.namespace
            && self.produced_at == other.produced_at
            && self.trust == other.trust
            && self.stability == other.stability
            && self.digest == other.digest
            && self.bytes == other.bytes
    }

    pub(crate) fn from_fragment(fragment: &Fragment) -> Self {
        Self {
            label: fragment.label.as_str().to_owned(),
            section: fragment.section.as_str().to_owned(),
            provider: fragment.origin.provider.clone(),
            namespace: fragment.origin.namespace.clone(),
            produced_at: fragment.origin.produced_at,
            trust: match fragment.trust {
                harw_context::TrustClass::Instruction => "instruction",
                harw_context::TrustClass::Evidence => "evidence",
                harw_context::TrustClass::Data => "data",
            },
            stability: fragment.stability,
            digest: harw_types::ContentDigest::of(fragment.body.as_bytes()),
            bytes: u64::try_from(fragment.body.len()).unwrap_or(u64::MAX),
            tokens: fragment.cost.0,
        }
    }
}

/// Exact, in-memory omission attribution. Neither a fragment body nor its
/// digest is ever persisted in the request ledger.
pub(crate) struct OmittedFragment {
    facts: FragmentFacts,
    reason: harw_context::OmissionReason,
}

impl OmittedFragment {
    pub(crate) fn new(fragment: &Fragment, reason: harw_context::OmissionReason) -> Self {
        Self {
            facts: FragmentFacts::from_fragment(fragment),
            reason,
        }
    }
}

pub(crate) fn omission_reason_slug(reason: &harw_context::OmissionReason) -> &'static str {
    match reason {
        harw_context::OmissionReason::OverBudget => "over-budget",
        harw_context::OmissionReason::BelowCeiling => "below-ceiling",
        harw_context::OmissionReason::ExcludedByProgram => "excluded-by-program",
        harw_context::OmissionReason::Superseded => "superseded",
    }
}

/// Merkt sich die Fakten der gesammelten Fragmente, bevor die Montage sie
/// verbraucht.
pub(crate) fn snapshot(fragments: &[Fragment]) -> Vec<FragmentFacts> {
    fragments.iter().map(FragmentFacts::from_fragment).collect()
}

/// Baut die Ledger-Einträge eines Turns: je Fragment `Offered` oder
/// `Omitted`; ohne Auslassungsliste gelten alle als angeboten.
pub(crate) fn entries_for_turn(
    session_id: &str,
    turn_id: &str,
    facts: &[FragmentFacts],
    assembly: &ContextAssembly,
    selected: Option<&[FragmentFacts]>,
    exact_omissions: Option<&[OmittedFragment]>,
) -> Vec<LedgerEntry> {
    let omitted: HashSet<&str> = assembly
        .omitted_fragment_labels
        .iter()
        .map(String::as_str)
        .collect();
    let mut remaining = selected.map(|facts| facts.iter().collect::<Vec<_>>());
    let mut omitted_remaining = exact_omissions.map(|facts| facts.iter().collect::<Vec<_>>());
    facts
        .iter()
        .map(|fact| {
            let admitted = remaining.as_mut().and_then(|available| {
                let index = available.iter().position(|f| f.same_identity(fact))?;
                Some(available.swap_remove(index))
            });
            let is_omitted = if selected.is_some() {
                admitted.is_none()
            } else {
                omitted.contains(fact.label.as_str())
            };
            let kind = if is_omitted {
                LedgerKind::Omitted
            } else {
                LedgerKind::Offered
            };
            let mut entry = LedgerEntry::new(session_id, turn_id, kind, fact.label.clone());
            entry.provider = Some(fact.provider.clone());
            entry.trust = Some(fact.trust.to_owned());
            entry.bytes = Some(fact.bytes);
            entry.tokens = Some(admitted.map_or(fact.tokens, |f| f.tokens));
            if is_omitted {
                let reason = match &mut omitted_remaining {
                    Some(available) => available
                        .iter()
                        .position(|omitted| omitted.facts.same_identity(fact))
                        .map_or("omitted-by-assembly", |i| {
                            omission_reason_slug(&available.remove(i).reason)
                        }),
                    None => assembly
                        .omission_reasons
                        .iter()
                        .find(|(label, _)| label == &fact.label)
                        .map_or("omitted-by-assembly", |(_, reason)| reason.as_str()),
                };
                entry.reason = Some(reason.to_owned());
            }
            entry
        })
        .collect()
}

/// Record the assembled round. An empty round has no persisted fragments,
/// but must invalidate earlier live model/WorkDriver context revisions.
pub(crate) fn record_turn(
    sink: &dyn LedgerSink,
    session_id: &str,
    turn_id: &str,
    facts: &[FragmentFacts],
    assembly: &ContextAssembly,
    selected: Option<&[FragmentFacts]>,
    exact_omissions: Option<&[OmittedFragment]>,
) {
    let entries = entries_for_turn(
        session_id,
        turn_id,
        facts,
        assembly,
        selected,
        exact_omissions,
    );
    if entries.is_empty() {
        sink.record_empty_round(session_id, turn_id);
    } else {
        sink.record(&entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_context_ledger::MemoryLedger;

    fn facts(label: &str) -> FragmentFacts {
        FragmentFacts {
            label: label.to_owned(),
            section: "legacy.v1".to_owned(),
            provider: "memory".to_owned(),
            namespace: "memory".to_owned(),
            produced_at: jiff::Timestamp::UNIX_EPOCH,
            trust: "data",
            stability: harw_context::Stability::Fresh,
            digest: harw_types::ContentDigest::of(label.as_bytes()),
            bytes: 10,
            tokens: 3,
        }
    }

    #[test]
    fn omitted_labels_become_omitted_entries_and_the_rest_offered() {
        let assembly = ContextAssembly {
            included_fragment_labels: vec!["a".to_owned()],
            omitted_fragment_labels: vec!["b".to_owned()],
            omission_reasons: vec![("b".to_owned(), "over-budget".to_owned())],
            ..ContextAssembly::default()
        };
        let ledger = MemoryLedger::new();
        record_turn(
            &ledger,
            "s",
            "t",
            &[facts("a"), facts("b")],
            &assembly,
            None,
            None,
        );
        let all = ledger.entries();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].kind, LedgerKind::Offered);
        assert_eq!(all[1].kind, LedgerKind::Omitted);
        assert_eq!(all[1].reason.as_deref(), Some("over-budget"));
        assert_eq!(all[0].trust.as_deref(), Some("data"));
    }

    #[test]
    fn selected_identity_distinguishes_duplicate_labels() {
        let first = facts("shared");
        let mut second = first.clone();
        second.provider = "other".to_owned();
        let mut admitted = second.clone();
        admitted.tokens = 50;
        let assembly = ContextAssembly {
            included_fragment_labels: vec!["shared".to_owned()],
            omitted_fragment_labels: vec!["shared".to_owned()],
            omission_reasons: vec![("shared".to_owned(), "superseded".to_owned())],
            ..ContextAssembly::default()
        };
        let entries = entries_for_turn(
            "s",
            "t",
            &[first, second],
            &assembly,
            Some(&[admitted]),
            None,
        );
        assert_eq!(entries[0].kind, LedgerKind::Omitted);
        assert_eq!(entries[1].kind, LedgerKind::Offered);
        assert_eq!(entries[1].tokens, Some(50));
    }

    #[test]
    fn empty_round_is_observed_without_fabricating_fragment_records() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = harw_context_ledger::FileLedger::open(dir.path(), 4096)?;
        let ephemeral = harw_context_ledger::EphemeralRootLedger::new("s");
        for ledger in [&file as &dyn LedgerSink, &ephemeral as &dyn LedgerSink] {
            let empty = || record_turn(ledger, "s", "t", &[], &ContextAssembly::default(), None, None);
            assert!(ledger.observed_turn_snapshot("s", "t").is_none());
            empty();
            let first = ledger.observed_turn_snapshot("s", "t").ok_or("missing empty round")?;
            assert_eq!(first.0, harw_context_ledger::TurnActivity::default());
            ledger.record(&[LedgerEntry::new("s", "t", LedgerKind::Offered, "fact")]);
            let populated = ledger.observed_turn_snapshot("s", "t").ok_or("missing offered round")?;
            empty();
            let next = ledger.observed_turn_snapshot("s", "t").ok_or("missing later round")?;
            assert_eq!(next.0, populated.0);
            assert!(next.1 > populated.1 && populated.1 > first.1);
        }
        let bytes = std::fs::read_to_string(dir.path().join(harw_context_ledger::LEDGER_FILE))?;
        assert_eq!(bytes.lines().count(), 1);
        record_turn(&ephemeral, "foreign", "t", &[], &ContextAssembly::default(), None, None);
        assert!(ephemeral.observed_turn_snapshot("foreign", "t").is_none());
        ephemeral.close();
        record_turn(&ephemeral, "s", "t", &[], &ContextAssembly::default(), None, None);
        assert!(ephemeral.observed_turn_snapshot("s", "t").is_none());
        Ok(())
    }

    #[test]
    fn an_empty_turn_writes_nothing() {
        let ledger = MemoryLedger::new();
        record_turn(
            &ledger,
            "s",
            "t",
            &[],
            &ContextAssembly::default(),
            None,
            None,
        );
        assert!(ledger.entries().is_empty());
    }
}
