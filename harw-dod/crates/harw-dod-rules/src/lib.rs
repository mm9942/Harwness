//! Regeln, Baselines und die Geburt eines Befunds (Knoten AW4-03,
//! Contract-Master `docs/design/build-history.md` §G.1).
//!
//! # Zweck
//! Diese Crate ist der Ort, an dem aus Beobachtungen — `HostSample` und
//! `SecurityEvent` aus `harw-dod-signals` — **Befunde** werden. Sie besitzt:
//! - [`Finding<S>`] und alle drei Typestate-Übergänge (Modul [`finding`]) —
//!   siehe unten, warum sie hier liegen und nicht in `harw-dod-signals`.
//! - `trait` [`rule::Rule`] und [`rule::RuleContext`] (Modul [`rule`]) — die
//!   reine Schnittstelle, die aus Beobachtungen Befunde macht.
//! - [`engine::run_rules`] (Modul [`engine`]) — führt alle Regeln aus und
//!   liefert ihre rohen Befunde (`Finding<Raw>`);
//!   [`engine::run_rules_checked`] zertifiziert sie zusätzlich mit einer
//!   stabilen Identität (`Finding<RuleChecked>`).
//! - Sieben konkrete Regeln (Modul [`rules`]): [`rules::EgressFlowRule`],
//!   [`rules::StructureDriftRule`], [`rules::BaselineDeviationRule`] und
//!   (PL-100 WP1.6) [`rules::ListenerNewRule`],
//!   [`rules::ExecWritablePathRule`], [`rules::SensorDegradedRule`],
//!   [`rules::PersistenceWriteRule`] — siehe [`rules`]-Moduldoku.
//! - Den persistierten Zustand der Regel `listener-new`
//!   ([`listener_history::ListenerHistory`], Modul [`listener_history`]):
//!   die Regel liest ihn nur, der Aufrufer lädt, lernt und speichert ihn.
//! - [`rule::RuleConfig`]: Konfiguration der Regeln (Workspace-Wurzeln,
//!   zusätzliche Home-Verzeichnisse, flüchtiger Portbereich).
//! - Den Baseline-Zugriff und die Baseline-Gate-Regel (Modul [`baseline`]).
//! - Die eine echte Konfidenz-Konvertierung im Baum (Modul [`confidence`]).
//! - [`advisory::correlate_advisories`] (Modul [`advisory`], Knoten AW7-06):
//!   den Intel-Scout-Join zwischen hereingereichten Advisories und dem
//!   tatsächlich gebauten `Cargo.lock` — siehe dortige Moduldoku, warum diese
//!   Funktion bewusst keine [`rule::Rule`] ist.
//!
//! # Warum `Finding<S>` hier lebt und nicht in `harw-dod-signals`
//! Der ursprüngliche Arbeitsplan legte `Finding<Raw|RuleChecked|Triaged>`
//! nach `harw-dod-signals`, mit `pub(crate)`-Konstruktoren dort. Das ist
//! unbaubar: von dort aus wären die Konstruktoren für die elf Sensor-Crates,
//! die `harw-dod-signals` einzeln importieren, unerreichbar, und das
//! Typestate-Muster funktioniert nur, wenn Typbesitzer und Übergangsbesitzer
//! dieselbe Crate sind. **Verbindlich (Contract-Master §G.1):** `Finding<S>`
//! und alle drei Übergänge leben in dieser Crate. `harw-dod-signals` enthält
//! kein `Finding` — wer es sucht, findet es hier. **Sensoren minten nie einen
//! Befund**; sie emittieren `HostSample` und `SecurityEvent`, aus denen
//! ausschließlich diese Crate ein `Finding` macht. Siehe [`finding`]-Moduldoku
//! für die vollständige Begründung, einschließlich der Analogie zu einer
//! Stelle, an der dieses Projekt genau diese Bewegung — Unausdrückbarkeit
//! statt Laufzeit-Check — bereits einmal verpasst hat.
//!
//! # Reinheitsauflage
//! Jede [`rule::Rule::evaluate`]-Implementierung ist eine reine Funktion:
//! kein I/O, kein Netz, kein Subprozess, **keine Systemuhr**. `now` kommt
//! ausschließlich über [`rule::RuleContext::now`] injiziert. Diese Auflage
//! ist der Grund, warum jede Regel in [`rules`] einen Determinismus-Test
//! trägt: zweimal mit demselben `RuleContext` ausgewertet, ergibt sie
//! byteidentische Befunde.
//!
//! # Die Baseline-Regel
//! Eine `Established`-Baseline darf `FindingKind::RuleTriggered` auslösen,
//! eine `Provisional`-Baseline nur `FindingKind::Anomaly`. Der Unterschied
//! ist der ganze Zweck des Status-Feldes: eine unbestätigte Beobachtung darf
//! keine Eskalation auslösen, sonst wird die Eskalationsleiter durch Rauschen
//! entwertet. Siehe [`baseline`]-Moduldoku für die Regel selbst
//! ([`baseline::finding_kind_for_status`]) und [`rules::BaselineDeviationRule`]
//! für ihre Verdrahtung in eine vollständige Regelauswertung.
//!
//! # Nebenläufigkeit
//! Alle Typen dieser Crate sind reine Werte ohne innere Veränderlichkeit:
//! `Send + Sync`. [`rule::Rule`] verlangt `Send + Sync` als Supertrait, damit
//! [`engine::run_rules`] mehrere Regeln parallel über denselben,
//! unveränderlichen [`rule::RuleContext`] laufen lassen könnte, ohne Sperren.
//!
//! # Fehler
//! Regeln, die Konfidenz-Konvertierung und das Baseline-Gate sind total. Wo
//! eine Regel nichts findet, liefert sie einen leeren `Vec`, nie einen
//! Fehler. Fehlertypen gibt es nur an den Rändern: beim Lesen und Triagieren
//! eines Records ([`RecordError`], [`TriageError`]), beim Lesen des
//! persistierten Listener-Zustands ([`ListenerHistoryError`]), beim
//! Konfigurieren der Regeln ([`RuleConfigError`]) und beim Prüfen
//! eines Baseline-Satzes ([`check_baselines`], [`BaselineError`]; eine
//! doppelte Metrik ist ein Fehler, kein „die letzte gewinnt", PL-100 WP1.7 —
//! die Regel selbst meldet einen solchen Satz als Befund, statt zu
//! schweigen).
//!
//! # Examples
//! ```rust
//! use harw_authority::NetworkScope;
//! use harw_code_graph::lockfile::LockedPackage;
//! use harw_dod_rules::advisory::{Advisory, correlate_advisories};
//! use harw_dod_rules::rule::{Rule, RuleContext};
//! use harw_dod_rules::rules::EgressFlowRule;
//! use harw_dod_rules::{FindingKind, run_rules, run_rules_checked, triage_record, Verdict};
//! use harw_dod_signals::{
//!     EventKind, SecurityEvent, SecurityEvidence, SecurityVerdict, Severity,
//!     VerdictClassification,
//! };
//! use harw_types::SensorId;
//! use semver::VersionReq;
//!
//! // 1. Regeln auswerten: `run_rules` führt alle Regeln aus und liefert
//! //    rohe, noch nicht geprüfte Befunde (`Finding<Raw>`).
//! let scope = NetworkScope::from_hosts(["docs.rs".to_owned()]);
//! let events = vec![SecurityEvent {
//!     sensor: SensorId::from_str("net-0"),
//!     observed_at: jiff::Timestamp::UNIX_EPOCH,
//!     actor: None,
//!     kind: EventKind::EgressFlow {
//!         destination: "evil.example.com".to_owned(),
//!         port: 443,
//!     },
//! }];
//! let ctx = RuleContext {
//!     now: jiff::Timestamp::UNIX_EPOCH,
//!     samples: &[],
//!     events: &events,
//!     baselines: &[],
//!     network_scope: &scope,
//!     listener_history: None,
//!     rule_config: None,
//! };
//! let raw = run_rules(&ctx)
//!     .into_iter()
//!     .find(|f| f.rule_id() == EgressFlowRule.id())
//!     .expect("EgressFlowRule löst aus");
//! assert_eq!(raw.kind(), FindingKind::RuleTriggered);
//!
//! // 2. Zertifizieren: `run_rules_checked` liefert dieselben Befunde als
//! //    `Finding<RuleChecked>`, jeweils mit frischer `FindingId`.
//! let checked = run_rules_checked(&ctx);
//! assert!(checked.iter().any(|f| f.rule_id() == EgressFlowRule.id()));
//!
//! // 3. Einen geprüften Befund einfrieren und mit einem an den Record
//! //    gebundenen Modell-Verdikt triagieren.
//!
//! let locked = vec![LockedPackage {
//!     name: "example-crate".to_owned(),
//!     version: "1.9.0".to_owned(),
//!     source: None,
//!     checksum: None,
//! }];
//! let advisories = vec![Advisory {
//!     id: "RUSTSEC-2024-0001".to_owned(),
//!     crate_name: "example-crate".to_owned(),
//!     vulnerable_ranges: vec![VersionReq::parse("<1.10.0").expect("gültiger Bereich")],
//!     severity: Severity::High,
//!     summary: "Beispiel-Advisory".to_owned(),
//! }];
//! // `run_rules` liefert nur `Finding<Raw>`; öffentliche Prägestellen für
//! // `Finding<RuleChecked>` sind `run_rules_checked` und `correlate_advisories`.
//! let finding = correlate_advisories(&advisories, &locked, jiff::Timestamp::UNIX_EPOCH)
//!     .into_iter()
//!     .next()
//!     .expect("Advisory trifft");
//! let evidence = SecurityEvidence::capture(vec![], vec![], jiff::Timestamp::UNIX_EPOCH)
//!     .expect("Beleg kodierbar");
//! let record = finding.record(evidence);
//! let verdict = SecurityVerdict::new(
//!     record.finding_id().clone(),
//!     record.digest(),
//!     VerdictClassification::Confirmed,
//!     Severity::High,
//!     "verwundbare Version im Lockfile".to_owned(),
//!     None,
//!     "security-triage-1".to_owned(),
//!     jiff::Timestamp::UNIX_EPOCH,
//! );
//! let triaged = triage_record(&record, &verdict).expect("Verdikt gebunden");
//! // Modelle bestätigen nie (PL-100 WP0.11): `Confirmed` wird gedeckelt.
//! assert_eq!(*triaged.verdict(), Verdict::NeedsReview);
//! ```
//!
//! # Stand
//! Ersetzt das Gerüst aus Knoten AW0-00. Inhalt aus Knoten **AW4-03**;
//! Ebene **L4** im Zielgraphen.

#![forbid(unsafe_code)]

pub mod advisory;
pub mod baseline;
pub mod confidence;
pub mod engine;
pub mod finding;
pub mod listener_history;
pub mod rule;
pub mod rules;

pub use advisory::{Advisory, correlate_advisories};
pub use baseline::{
    Baseline, BaselineError, PalaceStatus, check_baselines, finding_kind_for_status,
};
pub use confidence::epistemic_confidence_for;
pub use engine::{run_rules, run_rules_checked};
pub use finding::{
    Finding, FindingKind, FindingRecord, Raw, RecordError, RuleChecked, TriageError, Triaged,
    Verdict, triage_record,
};
// Die Entscheidung eines Menschen (PL-100 WP0.11, an den Record-Digest
// gebunden): vorerst nur in den Tests dieser Crate (`compile_fail`-Doctests an
// `TriageError` belegen das). Das Feature `operator-decision` kehrt erst mit
// `harw-escalator` (PL-100 WP 3.2) zurück, abgesichert durch das xtask-Gate
// `operator-decision`. Die übrigen Wege zu einem `Finding<Triaged>` mit
// `Verdict::Confirmed` (`triage`, `triaged_finding_for_test`) stehen hinter
// `test-support`, das dasselbe Gate (Regel (d)) nur aus Dev-Abhängigkeiten
// zulässt. Ein produktiver Build erzeugt deshalb keinen `Finding<Triaged>`
// mit `Verdict::Confirmed` und erreicht so keine Stufe der
// Eskalationsleiter; der Wert `Verdict::Confirmed` selbst bleibt öffentlich
// (z. B. `Verdict::from_classification`), erst `triage_record` deckelt ihn.
#[cfg(any(test, feature = "operator-decision"))]
pub use finding::{OperatorDecision, triage_record_operator};
// Ungebundene Triage mit frei wählbarem Urteil — nur für Tests (siehe
// `finding.rs`-Moduldoku, „Modelle beraten, Menschen bestätigen").
#[cfg(any(test, feature = "test-support"))]
pub use finding::triage;
// Nur für Tests abhängiger Crates (Feature `test-support`, z. B. von
// `harw-dod-escalate`s `Ladder`-Tests genutzt) — siehe `finding.rs`-Moduldoku
// zu `triaged_finding_for_test` für die Begründung und die geschützte
// Invariante.
#[cfg(any(test, feature = "test-support"))]
pub use finding::triaged_finding_for_test;
pub use listener_history::{
    BindClass, ListenerHistory, ListenerHistoryError, ListenerKey, ListenerOwner, ListenerPort,
    ListenerProtocol,
};
pub use rule::{Rule, RuleConfig, RuleConfigError, RuleContext};
pub use rules::{
    BaselineDeviationRule, EgressFlowRule, ExecWritablePathRule, ListenerNewRule,
    PersistenceWriteRule, SensorDegradedRule, StructureDriftRule,
};

// Test-Fehlertyp (Bible R087/R165/R182), nur für Tests.
#[cfg(test)]
mod test_support;
