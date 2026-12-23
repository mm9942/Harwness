//! Where a finding or an incident comes from, one fact at a time. A fact the
//! server could not establish says why. A fact that does not apply is left out.

use super::{Deserialize, Serialize, label};

pub const MAX_ORIGIN_FACTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    Host,
    Sensor,
    User,
    Process,
    Service,
    Container,
    Port,
    Protocol,
    BindAddress,
    RemoteAddress,
    Path,
    #[serde(other)]
    Unknown,
}

/// How a value was established. `Unknown` is a missing value, never an empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginCertainty {
    Observed,
    Derived,
    #[serde(other)]
    Unknown,
}

/// Why a value is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginReason {
    NoPermission,
    ProcessEnded,
    /// The producer predates the fact or did not record it.
    NotReported,
    SeveralSources,
    Withheld,
    UnverifiedSource,
    #[serde(other)]
    Other,
}

/// A value together with its certainty, or the reason why there is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ReceivedFact")]
pub struct OriginFact {
    pub kind: OriginKind,
    /// Untrusted plain text, already escaped and bounded by the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub certainty: OriginCertainty,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<OriginReason>,
}

#[derive(Deserialize)]
struct ReceivedFact {
    kind: OriginKind,
    #[serde(default)]
    value: Option<String>,
    certainty: OriginCertainty,
    #[serde(default)]
    reason: Option<OriginReason>,
}

impl From<ReceivedFact> for OriginFact {
    /// A certainty of a newer host reads as unknown, whatever arrives with it.
    /// How far to trust a value is not known here, so it is dropped, and a
    /// missing reason is filled in. One such fact never costs the snapshot.
    fn from(fact: ReceivedFact) -> Self {
        let unknown = fact.certainty == OriginCertainty::Unknown;
        Self {
            kind: fact.kind,
            value: fact.value.filter(|_| !unknown),
            certainty: fact.certainty,
            reason: if unknown {
                Some(fact.reason.unwrap_or(OriginReason::Other))
            } else {
                fact.reason
            },
        }
    }
}

/// Describes the observation only. It grants no control over the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingOrigin {
    pub facts: Vec<OriginFact>,
    /// Absent is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen_unix: Option<i64>,
    /// Absent is unknown, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrences: Option<u64>,
}

impl OriginFact {
    fn valid(&self) -> bool {
        let known = self.certainty != OriginCertainty::Unknown;
        self.value.is_some() == known
            && self.reason.is_none() == known
            && self.value.as_deref().is_none_or(label)
    }
}

impl FindingOrigin {
    pub(super) fn valid(&self) -> bool {
        self.facts.len() <= MAX_ORIGIN_FACTS
            && self.first_seen_unix.is_none_or(|at| at > 0)
            && self.occurrences != Some(0)
            && self.facts.iter().enumerate().all(|(i, fact)| {
                // Different kinds of a newer host share the unknown kind.
                fact.valid()
                    && (fact.kind == OriginKind::Unknown
                        || self.facts[..i].iter().all(|other| other.kind != fact.kind))
            })
    }

    /// An unverified export can explain what is missing, but establish nothing,
    /// neither a fact nor a total.
    pub(super) fn claims_nothing(&self) -> bool {
        self.first_seen_unix.is_none()
            && self.occurrences.is_none()
            && self
                .facts
                .iter()
                .all(|fact| fact.certainty == OriginCertainty::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dod::{ExportSource, FindingRow, MAX_LABEL_BYTES, ReadState, Snapshot};
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn observed(kind: OriginKind, value: &str) -> OriginFact {
        OriginFact {
            kind,
            value: Some(value.into()),
            certainty: OriginCertainty::Observed,
            reason: None,
        }
    }

    fn missing(kind: OriginKind, reason: OriginReason) -> OriginFact {
        OriginFact {
            kind,
            value: None,
            certainty: OriginCertainty::Unknown,
            reason: Some(reason),
        }
    }

    fn origin() -> FindingOrigin {
        FindingOrigin {
            facts: vec![
                observed(OriginKind::Port, "8080"),
                missing(OriginKind::Process, OriginReason::NoPermission),
            ],
            first_seen_unix: Some(12),
            occurrences: Some(3),
        }
    }

    fn snapshot(origin: Option<FindingOrigin>) -> Snapshot {
        let mut snapshot = Snapshot::no_assignments();
        snapshot.source = ExportSource::System;
        snapshot.findings_state = ReadState::Readable;
        snapshot.findings.push(FindingRow {
            id: "finding".into(),
            rule: "listener-new".into(),
            severity: "high".into(),
            observed_unix: 12,
            summary: "evidence".into(),
            instance: None,
            sequence: None,
            scope_obfuscated: false,
            basis: None,
            sensor: None,
            record_digest: None,
            containment: None,
            attribution: None,
            origin,
        });
        snapshot
    }

    #[test]
    fn origin_round_trips_and_stays_absent_for_an_older_host() -> TestResult {
        let current = snapshot(Some(origin()));
        current.validate()?;
        let wire = serde_json::to_value(&current)?;
        assert_eq!(
            wire["findings"][0]["origin"],
            json!({
                "facts": [
                    {"kind": "port", "value": "8080", "certainty": "observed"},
                    {"kind": "process", "certainty": "unknown", "reason": "no_permission"},
                ],
                "first_seen_unix": 12, "occurrences": 3,
            })
        );
        assert_eq!(serde_json::from_value::<Snapshot>(wire)?, current);

        let older = snapshot(None);
        let wire = serde_json::to_value(&older)?;
        assert!(wire["findings"][0].get("origin").is_none());
        assert_eq!(serde_json::from_value::<Snapshot>(wire)?, older);

        // Unreported totals are not zero.
        let sparse: FindingOrigin = serde_json::from_value(json!({"facts": []}))?;
        assert_eq!((sparse.first_seen_unix, sparse.occurrences), (None, None));
        Ok(())
    }

    #[test]
    fn values_of_a_newer_host_become_unknown_without_losing_the_snapshot() -> TestResult {
        let mut wire = serde_json::to_value(snapshot(None))?;
        wire["findings"][0]["origin"] = json!({
            "facts": [
                {"kind": "satellite", "value": "a", "certainty": "observed", "later": 1},
                {"kind": "moon_phase", "value": "b", "certainty": "derived"},
                {"kind": "user", "value": "root (uid 0)", "certainty": "guessed"},
                {"kind": "path", "certainty": "unknown", "reason": "cosmic_ray"},
                {"kind": "service", "certainty": "pending"},
                {"kind": "process", "value": "sshd", "certainty": "guessed",
                 "reason": "process_ended"},
            ],
            "later": true,
        });
        let decoded: Snapshot = serde_json::from_value(wire)?;
        decoded.validate()?;
        let facts = &decoded.findings[0].origin.as_ref().ok_or("origin")?.facts;
        assert_eq!(facts[0], observed(OriginKind::Unknown, "a"));
        assert_eq!(facts[1].kind, OriginKind::Unknown);
        assert_eq!(facts[1].certainty, OriginCertainty::Derived);
        assert_eq!(facts[2], missing(OriginKind::User, OriginReason::Other));
        assert_eq!(facts[3], missing(OriginKind::Path, OriginReason::Other));
        assert_eq!(facts[4], missing(OriginKind::Service, OriginReason::Other));
        assert_eq!(
            facts[5],
            missing(OriginKind::Process, OriginReason::ProcessEnded)
        );
        Ok(())
    }

    #[test]
    fn contradictory_duplicate_and_unbounded_facts_are_refused() {
        let changes: [fn(&mut FindingOrigin); 12] = [
            |o| o.facts[0].value = None,
            |o| o.facts[0].reason = Some(OriginReason::Other),
            |o| o.facts[0].certainty = OriginCertainty::Unknown,
            |o| o.facts[1].value = Some("sshd".into()),
            |o| o.facts[1].reason = None,
            |o| o.facts[1].certainty = OriginCertainty::Derived,
            |o| o.facts[1].kind = OriginKind::Port,
            |o| o.facts[0].value = Some(String::new()),
            |o| o.facts[0].value = Some("a\nb".into()),
            |o| o.facts[0].value = Some("x".repeat(MAX_LABEL_BYTES + 1)),
            |o| o.first_seen_unix = Some(0),
            |o| o.occurrences = Some(0),
        ];
        for (case, change) in changes.into_iter().enumerate() {
            let mut bad = origin();
            change(&mut bad);
            assert!(
                snapshot(Some(bad)).validate().is_err(),
                "accepted invalid case {case}"
            );
        }
        let mut full = origin();
        full.facts = vec![observed(OriginKind::Unknown, "a"); MAX_ORIGIN_FACTS];
        assert!(snapshot(Some(full.clone())).validate().is_ok());
        full.facts.push(observed(OriginKind::Unknown, "a"));
        assert!(snapshot(Some(full)).validate().is_err());
    }

    #[test]
    fn an_unverified_export_only_explains_what_is_missing() -> TestResult {
        let mut view = snapshot(Some(origin()));
        view.source = ExportSource::Unverified;
        assert!(view.validate().is_err());
        let explained = FindingOrigin {
            facts: vec![missing(OriginKind::Host, OriginReason::UnverifiedSource)],
            first_seen_unix: None,
            occurrences: None,
        };
        view.findings[0].origin = Some(explained.clone());
        view.validate()?;
        for (first_seen_unix, occurrences) in [(Some(12), None), (None, Some(3))] {
            view.findings[0].origin = Some(FindingOrigin {
                first_seen_unix,
                occurrences,
                ..explained.clone()
            });
            assert!(view.validate().is_err());
        }
        Ok(())
    }
}
