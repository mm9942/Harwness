//! Regelauswertung über eingefrorene Beweise — der erste geschlossene
//! Produktionspfad zwischen Sensor und Regelwerk (Behebung von Bruch 1, Knoten
//! AW2-19).
//!
//! # Wo im Zyklus die Regeln laufen
//! [`crate::poll_once`] ruft je Zyklus [`RuleCycle::evaluate`] auf, nachdem
//! `poll_all` und die IPC-Inbox den Puffer befüllt haben. `evaluate` friert
//! über [`harw_dod_sentinel::EvidenceBuffer::freeze_since`] nur das **Delta**
//! seit dem vorigen Zyklus ein und übergibt genau dieses
//! [`harw_dod_signals::SecurityEvidence`] an [`report_findings`] — nicht den
//! noch veränderlichen Puffer und nicht den ganzen Ring. `now` ist dabei
//! dasselbe `jiff::Timestamp`, das `poll_once` bereits für `poll_all` gelesen
//! hat (`Timestamp::now()` läuft ausschließlich dort, an der einen
//! Kompositionswurzel dieses Binaries) — [`run_rules_checked`] selbst liest
//! nie die Systemuhr, siehe `harw_dod_rules::rule`-Moduldoku.
//!
//! # Delta-Auswertung statt Befund-Flut (PL-100 WP0.1)
//! Der Ring ([`harw_dod_sentinel::EvidenceBuffer`]) wird nie geleert; er ist
//! der Kontextspeicher, dessen vollen Inhalt `freeze()` weiterhin liefert.
//! Früher lief jeder Zyklus über den ganzen Ring, und jedes Ereignis wurde
//! so lange in jedem Zyklus erneut zu einem Befund mit neuer `FindingId`,
//! wie es im Ring lag. [`RuleCycle`] hält stattdessen die
//! [`harw_dod_sentinel::BufferMark`] des vorigen Zyklus: jedes Ereignis und
//! jedes Sample läuft genau einmal durch die Regeln, egal wie viele Zyklen
//! der Ring es noch hält. Verdrängt der Ring Einträge, bevor sie ausgewertet
//! wurden (mehr Ankünfte in einem Zyklus, als er fasst), meldet `evaluate`
//! deren Anzahl per `tracing::warn!` (nur Zähler, keine Inhalte, höchstens
//! eine Zeile je Stunde, siehe [`crate::log_gate`]), statt sie
//! still zu verlieren. Die Attribution (siehe unten) läuft über dasselbe
//! Delta.
//!
//! # Entprellung wiederholter Befunde (PL-100 WP0.4)
//! Auch über das Delta erzeugt ein lauter Dienst viele gleichartige Befunde.
//! [`report_findings`] bestimmt deshalb je Befund seine Herkunft
//! ([`FindingOrigin`]: `uid`, `cgroup_kid`, grobes Subjekt des auslösenden
//! Ereignisses) und daraus den `dedup_key`
//! ([`crate::throttle::DedupKey`]); eine `cgroup_kid` zählt darin nur für
//! den laufenden Boot ([`RuleInputs::boot`], im Betrieb über
//! `RuleCycle::with_boot`). Mit einem
//! [`crate::throttle::FindingThrottle`] (im Betrieb immer,
//! [`RuleCycle::with_throttle`]) wird eine Wiederholung innerhalb der
//! Abklingzeit nur gezählt (`occurrences`, Metrik
//! [`SECURITY_FINDING_SUPPRESSED_TOTAL`], `debug`) und weder ins Journal
//! (`warn`) noch in den Export geschrieben; siehe `crate::throttle` für
//! Abklingzeit, echte Änderungen und den gespeicherten Zustand. Die
//! Herkunft wird wie die Cgroup-Zuordnung (unten) ohne Eingriff ins
//! Regelwerk bestimmt: die Regeln laufen zusätzlich je **einzelnem**
//! Ereignis des Deltas; ein Befund des vollen Laufs übernimmt die Merkmale,
//! die alle Einzelläufe mit seiner Signatur gemeinsam haben. Stammt nicht
//! jeder Befund dieser Signatur aus einem Einzelereignis, bleiben `uid` und
//! `cgroup_kid` leer; ohne jedes Einzelereignis ist das Subjekt der Digest
//! der Zusammenfassung. Für `listener-new` zählt dabei je Signatur die Zahl
//! verschiedener [`ListenerKey`]s statt der Ereignisse: ein Dienst auf IPv4
//! und IPv6 ist ein Schlüssel und ein Befund aus zwei Ereignissen. Der
//! Sammelbefund eines Besitzers über seine überzähligen Listener hat keinen
//! passenden Einzellauf; seine Herkunft ist das, was diese Listener
//! gemeinsam haben. Wo sich die auslösenden Ereignisse unterscheiden, sagt
//! es [`FindingOrigin::several_sources`]. Die Kernel-ID einer Cgroup stammt aus der
//! [`crate::cgroup_resolve::CgroupKids`] des Zyklus, in dem die Sonde sie
//! geliefert hat.
//!
//! # Spool-Record und Export v3 (PL-100 WP0.12)
//! Dieselben Einzelläufe liefern je Befund seine **auslösenden Ereignisse**
//! (Indizes im Delta, höchstens [`MAX_TRIGGER_EVENTS`]): die Ereignisse,
//! deren Einzellauf die Signatur des Befundes erzeugt. Mit einem
//! Spool-Schreiber ([`RuleCycle::with_spool`], im Betrieb mit
//! `--findings-export`) wird jeder **gemeldete** Befund über
//! [`harw_dod_sentinel::spool::slice_record`] mit diesen Ereignissen plus
//! höchstens [`harw_dod_sentinel::spool::MAX_CONTEXT_EVENTS`] jüngsten
//! übrigen Ereignissen des Rings eingefroren (≤ 64 KiB) und an
//! [`crate::spool_writer::SpoolWriter`] übergeben; nur ein eingereihter
//! Record bekommt seinen `record_digest` in die Exportzeile. Die Zeile
//! trägt außerdem den Throttle-Stempel, `cgroup_kid`, Art und Härte und
//! eine [`crate::export::EvidenceCard`] der auslösenden Ereignisse (siehe
//! `crate::export`, Schema v3). Unterdrückte Wiederholungen erzeugen weder
//! Record noch Zeile. Jede Zeile mit passendem Einzelereignis nennt außerdem
//! ihre Herkunft ([`crate::export::ExportOrigin`]): was **alle** passenden
//! Ereignisse gemeinsam haben, auch jenseits von [`MAX_TRIGGER_EVENTS`] und
//! ohne `dispatch`. Sie steht weder im Record noch in einer Logzeile.
//!
//! # Journal-Hygiene (PL-100 WP0.6, WP1.6)
//! Auf `warn` stehen je Regel und Schwere der erste gemeldete Befund und
//! danach höchstens stündlich die Anzahl ([`FindingLog`]); vollständig sind
//! nur Export, Spool und Telemetrie. Eine Zeile trägt nur `rule_id`,
//! `severity` und einen Zähler. Kennungen (`finding_id`, `dedup_key`), Art, Härte,
//! `first_seen`, Meldegrund, Zusammenfassung, Scope (Pfad), `uid` und
//! `cgroup_kid` stehen nur auf `debug`, die Zusammenfassung dort zusätzlich
//! `Debug`-escapt: Zusammenfassungen der Pfadregeln (`exec-writable-path`,
//! `persistence-write`) tragen escapte Pfade samt Kontonamen
//! (`/home/<name>/…`), andere Ziele und erzeugerbestimmten Text. Ein
//! Angreifer kann so weder Steuerzeichen noch Ziele ins Journal schreiben,
//! und das Journal verrät weder beobachtete Ziele noch Kontonamen.
//!
//! # Warum der Sentinel nichts durchsetzt
//! Dieses Binary ist die **unprivilegierte** Sammelstelle (siehe
//! `crate`-Moduldoku, Abschnitt „Das erste vollständig unprivilegierte
//! Binary"). [`run_rules_checked`] liefert
//! `Finding<`[`harw_dod_rules::RuleChecked`]`>` — zertifiziert (je Befund eine
//! frische `FindingId`), aber noch nicht triagiert. Der nächste Typestate-Schritt,
//! [`harw_dod_rules::triage_record`] über einen eingefrorenen
//! [`harw_dod_rules::FindingRecord`], entscheidet über
//! [`harw_dod_rules::Verdict`] (`Confirmed`/`FalsePositive`/`NeedsReview`;
//! ein Modell-Urteil höchstens `NeedsReview`) und ist eine Bewertung, die
//! dieses Binary bewusst nicht trifft: eine automatische Triage im
//! unprivilegierten Sammler wäre der erste Schritt Richtung Durchsetzung,
//! und Durchsetzung ist nicht seine Aufgabe. Dieses Modul **meldet** jeden
//! zertifizierten Befund stattdessen über den bereits vorhandenen
//! Ausgabeweg dieses Binaries: denselben `Arc<dyn
//! harw_observe::TelemetrySink>` (im Betrieb ein
//! [`harw_observe_file::FileSink`]), über den [`harw_dod_sentinel::metrics`]
//! bereits Sensor-Zähler schreibt, ergänzt um eine begrenzte, inhaltsarme
//! `tracing`-Meldung (siehe „Journal-Hygiene"). Der Findings-Export und
//! der Spool (siehe oben, „Spool-Record und Export v3") sind die einzigen
//! weiteren Ausgabewege.
//!
//! # Was zwischen einem Befund und einer durchgesetzten Aktion weiterhin fehlt
//! **Das ist Bruch 2, ausdrücklich benannt, nicht gebaut:** ein
//! `Finding<RuleChecked>`, wie dieses Modul es erzeugt, ist weder triagiert
//! noch eskaliert. Bis heute ruft kein Produktionspfad
//! [`harw_dod_rules::triage_record`] auf, und `harw-warden` (der fertige Empfänger
//! eines `WardenActionRequest`, mit `Action::authorize`) hat keinen Sender.
//! Der fehlende Knoten wäre `harw-dod-escalate` (bereits als Bezeichner in
//! `harw_dod_rules::engine`-Moduldoku referenziert, Knoten AW5-03): ein
//! **privilegierterer** Prozess, der die von diesem unprivilegierten
//! Sentinel gemeldeten `Finding<RuleChecked>` — z. B. aus derselben
//! Telemetriedatei zurückgelesen, oder über einen eigenen, noch zu
//! entwerfenden Kanal — entgegennimmt, triagiert und bei `Verdict::Confirmed`
//! einen `WardenActionRequest` an `harw-warden` sendet. Dieser Sentinel baut
//! diesen Weg absichtlich nicht: er bliebe sonst nicht mehr die
//! unprivilegierte Sammelstelle, die er sein soll.
//!
//! # Das Privilegienbudget dieser Kante
//! `harw-dod-rules` selbst trägt keine erhöhte Fähigkeit — es ist reine
//! Regellogik. Die Kante zieht aber ein erhebliches **transitives**
//! Abhängigkeitsgewicht in dieses unprivilegierte Binary: nachgezählt (ohne
//! `cargo`, durch manuelles Verfolgen jeder `Cargo.toml` im Pfad) fügt
//! `harw-dod-rules` diesem Binary **21 neue Einträge** im Abhängigkeitsbaum
//! hinzu, die vorher nicht erreichbar waren — `harw-dod-rules` selbst plus
//! zwanzig weitere: `harw-sandbox`, `harw-knowledge`, `harw-research`,
//! `harw-code-graph` (bereits vorher über andere Pfade erreichbar, taucht
//! deshalb *nicht* unter den zwanzig auf), sowie — transitiv über
//! `harw-knowledge` → `harw-model-catalog` — `harw-agent-dsl`,
//! `harw-config`, `harw-context`, `harw-job-runtime`, `harw-lens-types`,
//! `harw-model-catalog`, `harw-plan`, `harw-session-store` und die externen
//! Crates `fs4`, `ipnet`, `reqwest`, `secrecy`, `serde_norway`, `tempfile`,
//! `time`, `tokio`, `tracing`. Bemerkenswert: **`reqwest` und `tokio`** —
//! ein vollständiger asynchroner HTTP-Client-Stack — erreichen dieses
//! Binary damit zum ersten Mal, obwohl keine Regel dieser Crate je ein Netz
//! anspricht. Diese Beobachtung wird hier gemeldet, wie vom Arbeitsauftrag
//! verlangt, und **nicht** dadurch aufgelöst, dass diese Kante wieder
//! entfernt wird — die Regeln sind ohne `harw-dod-rules` nicht erreichbar,
//! und das ist genau der Bruch, den dieser Knoten schließt. Ob das
//! Abhängigkeitsgewicht für ein `CapabilityBoundingSet=`-leeres Binary
//! tragbar ist, entscheidet das Abhängigkeits-Gate, nicht dieses Modul.
//!
//! # Ein leerer Regellauf ist kein Fehler
//! [`report_findings`] liefert `0`, wenn keine Regel etwas ausgelöst hat —
//! das ist der Normalfall in den meisten Zyklen, kein degradierter Zustand.
//! Ein degradierter Sensor liefert weniger Beobachtungen an
//! [`harw_dod_rules::rule::RuleContext`], nie andere; der
//! Degradationsautomat in [`harw_dod_sentinel::Sentinel`] bleibt davon
//! vollständig unberührt.
//!
//! # Der Netzbereich kommt aus der DoD-Konfiguration (PL-100 WP0.3)
//! [`harw_dod_rules::rule::RuleContext::network_scope`] ist der aus
//! `egress_allow_cidrs` des aktiven Profils der vertrauten
//! Systemkonfiguration (`/etc/harw-dod/config.toml`) gebaute
//! [`harw_authority::NetworkScope`] ([`network_scope_from_profile`]: je CIDR
//! ein [`harw_authority::EgressTarget::Cidr`]). Nur wenn kein Profil geladen
//! ist oder die Liste leer ist, bleibt er [`harw_authority::NetworkScope::empty`]
//! — dann liegt jedes beobachtete Ziel außerhalb des erlaubten Bereichs, und
//! [`harw_dod_rules::EgressFlowRule`] meldet jeden ausgehenden Fluss, den die
//! BPF-Sonde (`EventKind::EgressFlow`) über die IPC-Inbox liefert. `run`
//! warnt beim Start deutlich, wenn die Liste leer ist.
//!
//! # Listener-Historie und Regelkonfiguration (PL-100 WP1.6)
//! [`RuleCycle::with_listener_state`] gibt `listener-new` die persistierte
//! [`harw_dod_rules::ListenerHistory`] (`crate::listener_state`),
//! [`RuleCycle::with_rule_config`] allen Regeln die
//! [`harw_dod_rules::RuleConfig`] des Hosts (Workspace-Wurzel,
//! Home-Verzeichnisse aus `/etc/passwd`, flüchtiger Portbereich;
//! `crate::rule_config`). Beide gehen als [`RuleInputs`] in jeden Lauf von
//! [`report_findings`] — auch in die Einzel- und Cgroup-Läufe der
//! Attribution, damit deren Signaturen zu denen des vollen Laufs passen. Die
//! Regeln sehen die Historie **vor** dem Zyklus; danach lernt sie die
//! Listener des Deltas mit derselben Konfiguration.
//!
//! # Was dieser Kontext (noch) nicht befüllt
//! [`harw_dod_rules::rule::RuleContext::baselines`] ist ein leerer Schnitt
//! — dieses Binary hält keine Verbindung zu `harw-knowledge`s Baseline-Palast.
//! [`harw_dod_rules::BaselineDeviationRule`] löst deshalb nie aus (keine
//! Baseline, gegen die abgewichen werden könnte), und der Sample-Zweig von
//! [`harw_dod_rules::StructureDriftRule`] („neue Metrik ohne Baseline")
//! schweigt bewusst; ihr Ereignis-Zweig arbeitet mit den registrierten
//! Sensoren (`harw-dod-workspace`, `harw-dod-scanreport`) produktiv. Das ist
//! keine stille Lücke: das Feld ist hier benannt, zusammen mit der
//! Konsequenz.
//!
//! # Zähler → Raten vor den Regeln (PL-100 WP0.14)
//! cpu, netcounters und blockio melden kumulative Zähler. [`RuleCycle`]
//! hält deshalb eine [`crate::rates::RateStage`]: `evaluate` leitet aus den
//! Samples jedes Deltas, bevor die Regeln laufen, je kumulativem Zähler eine
//! Rate je Sekunde ab (`"<metric>.rate"`, erste Beobachtung und Zählerreset
//! ohne Rate), und [`report_findings`] gibt den Regeln die rohen Samples
//! **und** diese Raten als `RuleContext::samples`. Die Attribution (unten)
//! läuft nur über Ereignisse und bleibt davon unberührt. Solange
//! `baselines` leer ist (vorheriger Abschnitt), wertet keine Regel die Raten
//! aus; sie erzeugen also keinen Befund. Siehe `crate::rates` für die
//! kumulativen Metriken, die Reset-Behandlung und die Obergrenze des
//! Zustands.
//!
//! # Cgroup attribution of a finding (PL-97 E4)
//! A `Finding<RuleChecked>` does not name the event it came from. The
//! export's optional `scope` is therefore derived without touching the
//! rule engine: the rules run once over the cycle's delta evidence (these findings
//! are the ones reported, unchanged), and once more per resolved cgroup
//! over only the events whose actor carries that cgroup path (see
//! `crate::cgroup_resolve`). A finding of the full run gets a scope only
//! when its signature (rule, kind, severity, hardness, `observed_at` and
//! summary) is unambiguous: the full run produces it `k` times and the
//! per-cgroup runs produce it exactly `k` times, all under one cgroup path.
//! A signature that two cgroups produce, or that also stems from samples,
//! from events without a resolved cgroup, or from a rule that combines
//! events of several cgroups, gets no scope for any of its findings.
//! Attribution never guesses.
//!
//! # Nebenläufigkeit
//! [`report_findings`] läuft ausschließlich im Sammelthread, aus demselben
//! Aufrufkontext wie `poll_once` (siehe `crate`-Moduldoku, Abschnitt „Warum
//! `Sentinel` nicht von einem `Mutex` umschlossen wird"). `sink.record` ist
//! über `TelemetrySink: Send + Sync` aus jedem Thread aufrufbar, wird hier
//! aber nur aus diesem einen Thread heraus benutzt.
//!
//! # Fehler
//! Keine. [`run_rules_checked`] liefert kein `Result`, und diese Funktion
//! meldet nur
//! — sie bricht bei keiner Befundzahl ab.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use harw_authority::{EgressTarget, NetworkScope};
use harw_dod_config::ResolvedObservationProfile;
use harw_dod_rules::rule::{Rule, RuleContext};
use harw_dod_rules::{
    FindingKind, ListenerHistory, ListenerKey, ListenerNewRule, ListenerOwner, RuleConfig,
    run_rules, run_rules_checked,
};
use harw_dod_sentinel::spool::{MAX_CONTEXT_EVENTS, slice_record_with_trigger_coverage};
use harw_dod_sentinel::{BufferMark, EvidenceBuffer};
use harw_dod_signals::{
    EventKind, Hardness, HostSample, SecurityEvent, SecurityEvidence, Severity,
};
use harw_observe::{FieldValue, MetricValue, TelemetrySink};
use harw_types::ContentDigest;
use jiff::Timestamp;

use crate::cgroup_resolve::CgroupKids;
use crate::export::{DispatchOrigin, EvidenceCard, ExportOrigin, FindingsExporter, LineFields};
use crate::health_export::RingCounters;
use crate::listener_state::{ListenerHistoryHealth, ListenerState};
use crate::log_gate::{LogGate, LogStep};
use crate::rates::{RateStage, with_rates};
use crate::spool_writer::{EscalatorSpoolWriter, SpoolWriter};
use crate::throttle::{
    CoarseSubject, DedupKey, FindingThrottle, ThrottleDecision, ThrottleVerdict,
};

/// Höchstzahl gemerkter auslösender Ereignisse je Befund (Spool-Record und
/// `evidence_card`); weitere gleichartige Ereignisse zählen nur noch in die
/// Herkunft.
pub const MAX_TRIGGER_EVENTS: usize = 64;

/// Label-Feldname für die auslösende Regel ([`harw_dod_rules::Rule::id`]).
const RULE_LABEL: harw_observe::FieldName = harw_macros::field!("rule_id");
/// Label-Feldname für [`FindingKind`], über [`finding_kind_label`].
const KIND_LABEL: harw_observe::FieldName = harw_macros::field!("kind");

harw_macros::metrics! {
    /// Wie oft eine Regel seit Prozessstart einen Befund ausgelöst hat,
    /// aufgeschlüsselt nach der auslösenden Regel (`rule_id` — sieben
    /// mögliche Werte, die Regeln von [`harw_dod_rules::run_rules_checked`],
    /// siehe [`harw_dod_rules::rule::Rule::id`]: `"baseline-deviation"`,
    /// `"egress-flow"`, `"exec-writable-path"`, `"listener-new"`,
    /// `"persistence-write"`, `"sensor-degraded"`, `"structure-drift"`) und
    /// nach [`FindingKind`] (`kind` — zwei mögliche Werte:
    /// `"rule-triggered"`, `"anomaly"`). Kardinalität deshalb `bounded(14)`:
    /// sieben Regeln mal zwei Befundarten (PL-100 WP1.6). Eine weitere Regel
    /// verlangt eine neue Grenze (der Test
    /// `test_finding_metric_cardinality_covers_the_seven_rules` prüft sie).
    SECURITY_FINDING_TOTAL: counter, unit = count, labels = ["rule_id", "kind"], cardinality = bounded(14),
        name = "harw_sentinel_security_finding_total";
    /// Wie oft ein Befund seit Prozessstart innerhalb seiner Abklingzeit nur
    /// gezählt statt gemeldet wurde (PL-100 WP0.4, `crate::throttle`).
    /// [`SECURITY_FINDING_TOTAL`] zählt jeden Regeltreffer, auch diese.
    SECURITY_FINDING_SUPPRESSED_TOTAL: counter, unit = count, labels = [], cardinality = single,
        name = "harw_sentinel_security_finding_suppressed_total";
}

/// Ordnet einen [`FindingKind`] seinem Label-Wert für
/// [`SECURITY_FINDING_TOTAL`] zu.
///
/// Erschöpfendes `match` ohne Wildcard: eine dritte Befundart bricht diese
/// Funktion beim Kompilieren, statt die deklarierte Kardinalitätsgrenze
/// still zu verletzen — dasselbe Muster wie
/// `harw_dod_sentinel::metrics::BufferKind::label`.
const fn finding_kind_label(kind: FindingKind) -> &'static str {
    match kind {
        FindingKind::RuleTriggered => "rule-triggered",
        FindingKind::Anomaly => "anomaly",
    }
}

/// Stabile Kurzform der Art eines Sicherheitsereignisses — für Zählungen im
/// Journal statt des Ereignisinhalts (PL-100 WP0.6).
///
/// Erschöpfendes `match` ohne Wildcard: eine neue Ereignisart bricht den
/// Build, statt unter falschem Namen gezählt zu werden.
#[must_use]
pub const fn event_kind_label(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::ProcessExec { .. } => "process-exec",
        EventKind::FileWrite { .. } => "file-write",
        EventKind::EgressFlow { .. } => "egress-flow",
        EventKind::ListenerOpened { .. } => "listener-opened",
        EventKind::AuthEvent { .. } => "auth-event",
        EventKind::StructureDrift { .. } => "structure-drift",
        EventKind::SensorDegraded { .. } => "sensor-degraded",
    }
}

/// Zählt `events` je [`event_kind_label`] — der Journal-Ersatz für den
/// vollständigen Ereignisinhalt (`crate::poll_once`, `debug`).
///
/// # Returns
/// Höchstens sieben Einträge (eine je Ereignisart), sortiert nach Label.
#[must_use]
pub fn event_kind_counts(events: &[SecurityEvent]) -> BTreeMap<&'static str, u64> {
    let mut counts = BTreeMap::new();
    for event in events {
        let count: &mut u64 = counts.entry(event_kind_label(&event.kind)).or_insert(0);
        *count = count.saturating_add(1);
    }
    counts
}

/// Herkunft eines Befundes im Delta (PL-100 WP0.4): wer ihn ausgelöst hat
/// und worüber.
///
/// # Description
/// Bestimmt in [`report_findings`] (siehe Moduldoku, Abschnitt
/// „Entprellung wiederholter Befunde"). Jedes Feld ist nur gesetzt, wenn es
/// für **alle** Ereignisse mit der Signatur des Befundes gleich ist — nie
/// geraten.
///
/// # Concurrency
/// Reiner Werttyp, `Send + Sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingOrigin {
    /// `Actor::uid` des auslösenden Ereignisses.
    pub uid: Option<u32>,
    /// Kernel-ID der Cgroup des auslösenden Ereignisses (`cgroup_kid`).
    pub cgroup_kid: Option<u64>,
    /// Das grobe Subjekt für den `dedup_key`.
    pub subject: CoarseSubject,
    /// Ob sich die auslösenden Ereignisse in `uid`, Cgroup oder Subjekt
    /// unterscheiden. Trennt „mehrere Quellen" von „Quelle unbekannt"; geht
    /// nicht in den `dedup_key` ein.
    pub several_sources: bool,
}

impl FindingOrigin {
    /// Die Herkunft, die ein einzelnes auslösendes Ereignis beiträgt.
    ///
    /// `cgroup_kid` stammt aus `cgroup_kids` (aufgelöster Pfad des Zyklus)
    /// oder, für einen noch nicht aufgelösten Akteur, aus seiner rohen
    /// Kernel-ID.
    fn of_event(event: &SecurityEvent, cgroup_kids: &CgroupKids) -> Self {
        let actor = event.actor.as_ref();
        let cgroup_kid = actor.and_then(|actor| {
            actor
                .cgroup
                .as_ref()
                .and_then(|cgroup| cgroup_kids.kid_of(cgroup.as_str()))
                .or_else(|| actor.raw_cgroup_id())
        });
        Self {
            uid: actor.map(|actor| actor.uid),
            cgroup_kid,
            subject: CoarseSubject::of_event(event),
            several_sources: false,
        }
    }

    /// Die Herkunft eines Befundes ohne zuordenbares Einzelereignis.
    fn unattributed(summary: &str) -> Self {
        Self {
            uid: None,
            cgroup_kid: None,
            subject: CoarseSubject::of_summary(summary),
            several_sources: false,
        }
    }

    /// Behält nur, was `self` und `other` gemeinsam haben; ein
    /// abweichendes Subjekt fällt auf den Digest von `summary` zurück. Jede
    /// Abweichung setzt `several_sources` dauerhaft.
    fn merge(&mut self, other: &Self, summary: &str) {
        self.several_sources |= other.several_sources;
        if self.uid != other.uid {
            self.uid = None;
            self.several_sources = true;
        }
        if self.cgroup_kid != other.cgroup_kid {
            self.cgroup_kid = None;
            self.several_sources = true;
        }
        if self.subject != other.subject {
            self.subject = CoarseSubject::of_summary(summary);
            self.several_sources = true;
        }
    }

    /// Der `dedup_key` eines Befundes der Regel `rule_id` mit dieser
    /// Herkunft; `boot` ist der Boot, in dem `cgroup_kid` gilt
    /// ([`DedupKey::derive`]).
    #[must_use]
    pub fn dedup_key(&self, rule_id: &str, boot: Option<&str>) -> DedupKey {
        DedupKey::derive(rule_id, self.uid, self.cgroup_kid, boot, &self.subject)
    }
}

/// Begrenzt die Journalzeilen gemeldeter Befunde je Regel und Schwere.
///
/// # Description
/// Auch über die Entprellung hinaus kann ein Host sehr viele verschiedene
/// Befunde melden (jedes Ziel hat seinen eigenen `dedup_key`). Je Regel und
/// Schwere erscheint deshalb nur der erste Befund als eigene Zeile, danach
/// höchstens stündlich die Anzahl ([`crate::log_gate`]). Regelkennungen und
/// Schweren sind feste Mengen, die Karte bleibt klein.
///
/// # Concurrency
/// Lebt im Sammelthread in [`RuleCycle`], über alle Zyklen hinweg.
#[derive(Debug, Default)]
pub struct FindingLog {
    gates: BTreeMap<(&'static str, Severity), LogGate>,
}

impl FindingLog {
    /// Meldet einen Befund im Journal, wenn eine Zeile fällig ist.
    ///
    /// # Arguments
    /// - `rule_id` (`&'static str`), `severity` (`Severity`): die des
    ///   Befundes.
    /// - `occurrences` (`u64`): Zähler aus dem Throttle-Stempel.
    /// - `now` (`Instant`): monotone Zeit dieses Aufrufs.
    pub fn note(
        &mut self,
        rule_id: &'static str,
        severity: Severity,
        occurrences: u64,
        now: Instant,
    ) {
        match self.gates.entry((rule_id, severity)).or_default().hit(now) {
            LogStep::First => tracing::warn!(
                rule_id,
                severity = ?severity,
                occurrences,
                "security rule finding"
            ),
            LogStep::Repeat(reported) => log_finding_count(rule_id, severity, reported),
            LogStep::Quiet => {}
        }
    }

    /// Meldet gezählte Befunde, deren stündliche Zeile fällig ist, auch wenn
    /// seither keiner mehr dazukam.
    ///
    /// # Arguments
    /// - `now` (`Instant`): monotone Zeit dieses Aufrufs.
    pub fn flush(&mut self, now: Instant) {
        for ((rule_id, severity), gate) in &mut self.gates {
            if let Some(reported) = gate.overdue(now) {
                log_finding_count(*rule_id, *severity, reported);
            }
        }
    }
}

// Die stündliche Sammelzeile einer Regel und Schwere.
fn log_finding_count(rule_id: &'static str, severity: Severity, reported: u64) {
    tracing::warn!(
        rule_id,
        severity = ?severity,
        reported,
        "security rule findings since the last line; details are in the findings export"
    );
}

/// Wohin [`report_findings`] gemeldete Befunde gibt.
///
/// # Description
/// `Default` ist „nirgendwohin": kein Export, kein Spool, kein Kontext.
///
/// # Concurrency
/// Geliehene Ausgabewege des Sammelthreads, nur für einen Aufruf.
///
/// # Examples
/// ```rust,ignore
/// let outputs = ReportOutputs {
///     exporter: Some(&mut exporter),
///     ..ReportOutputs::default()
/// };
/// ```
#[derive(Debug, Default)]
pub struct ReportOutputs<'a> {
    /// Der optionale JSON-Lines-Export (`--findings-export`).
    pub exporter: Option<&'a mut FindingsExporter>,
    /// Der optionale Spool-Schreiber; ohne ihn entsteht kein Record und
    /// keine Zeile trägt `record_digest`.
    pub spool: Option<&'a SpoolWriter>,
    /// Die Ereignisse des Rings (älteste zuerst), aus denen der Kontext
    /// eines Records stammt; leer ohne Spool.
    pub context: &'a [&'a SecurityEvent],
    /// Die über Zyklen gehaltene Begrenzung der Journalzeilen; ohne sie gilt
    /// sie nur für diesen einen Aufruf.
    pub log: Option<&'a mut FindingLog>,
}

/// Was die Auswertung eines Zyklus außer den Beobachtungen braucht (PL-100
/// WP0.3/WP1.6).
///
/// # Description
/// Der erlaubte Netzbereich, die Listener-Historie **vor** diesem Zyklus
/// (`listener-new`) und die Regelkonfiguration des Hosts
/// (`crate::rule_config`). [`report_findings`] gibt dieselben Werte an den
/// vollen Regellauf **und** an die Einzel- und Cgroup-Läufe der
/// Attribution, damit deren Signaturen übereinstimmen. Der Boot geht nicht
/// an die Regeln, nur in den `dedup_key`.
///
/// # Concurrency
/// Geliehene Werte des Sammelthreads, `Copy`.
///
/// # Examples
/// ```rust,ignore
/// let inputs = RuleInputs {
///     listener_history: Some(&history),
///     rule_config: Some(&rule_config),
///     ..RuleInputs::scope_only(&scope)
/// };
/// ```
#[derive(Debug, Clone, Copy)]
pub struct RuleInputs<'a> {
    /// Erlaubter Netzbereich ([`network_scope_from_profile`]).
    pub network_scope: &'a NetworkScope,
    /// Die Listener-Historie; `None` (oder nicht vorbereitet): `listener-new`
    /// meldet nichts.
    pub listener_history: Option<&'a ListenerHistory>,
    /// Die Regelkonfiguration; `None` heißt Vorgaben.
    pub rule_config: Option<&'a RuleConfig>,
    /// Der Boot, in dem die `cgroup_kid` dieses Zyklus gelten; `None`, wenn
    /// unbekannt.
    pub boot: Option<&'a str>,
}

impl<'a> RuleInputs<'a> {
    /// Nur ein Netzbereich, ohne Listener-Historie, mit
    /// Vorgabe-Konfiguration und ohne bekannten Boot.
    ///
    /// # Arguments
    /// - `network_scope` (`&NetworkScope`): der erlaubte Netzbereich.
    #[must_use]
    pub const fn scope_only(network_scope: &'a NetworkScope) -> Self {
        Self {
            network_scope,
            listener_history: None,
            rule_config: None,
            boot: None,
        }
    }

    /// Der [`RuleContext`] über `samples` und `events` mit diesen Eingaben
    /// (ohne Baselines, siehe Moduldoku).
    fn context<'c>(
        self,
        now: Timestamp,
        samples: &'c [HostSample],
        events: &'c [SecurityEvent],
    ) -> RuleContext<'c>
    where
        'a: 'c,
    {
        RuleContext {
            now,
            samples,
            events,
            baselines: &[],
            network_scope: self.network_scope,
            listener_history: self.listener_history,
            rule_config: self.rule_config,
        }
    }
}

/// Baut den [`NetworkScope`] der Regeln aus dem aktiven DoD-Profil.
///
/// # Description
/// Jeder Eintrag von `egress_allow_cidrs` wird ein
/// [`EgressTarget::Cidr`] (PL-100 WP0.3); die Konfiguration hat die CIDRs
/// bereits normalisiert und auf Duplikate geprüft. Ohne Profil (eingebaute
/// Vorgaben, weil keine Systemkonfiguration existiert) oder mit leerer Liste
/// ist das Ergebnis [`NetworkScope::empty`] — jedes beobachtete Ziel liegt
/// dann außerhalb des erlaubten Bereichs (siehe Moduldoku).
///
/// # Arguments
/// - `profile` (`Option<&ResolvedObservationProfile>`): das aufgelöste
///   aktive Profil, falls eine Systemkonfiguration geladen wurde.
///
/// # Returns
/// Den erlaubten Netzbereich für [`RuleContext::network_scope`].
///
/// # Examples
/// ```rust,ignore
/// let scope = network_scope_from_profile(None);
/// assert!(scope.is_empty());
/// ```
#[must_use]
pub fn network_scope_from_profile(profile: Option<&ResolvedObservationProfile>) -> NetworkScope {
    profile.map_or_else(NetworkScope::empty, |profile| {
        NetworkScope::from_targets(
            profile
                .egress_allow_cidrs()
                .iter()
                .copied()
                .map(EgressTarget::Cidr),
        )
    })
}

/// Zustand der Regelauswertung über Poll-Zyklen hinweg.
///
/// # Description
/// Hält die [`BufferMark`] des zuletzt ausgewerteten Zyklus, den
/// konfigurierten [`NetworkScope`], den optionalen
/// [`FindingThrottle`], die kumulierten Zähler der vor der Auswertung
/// verdrängten Einträge ([`Self::ring_counters`], `health.json`) und den
/// vorigen Stand jedes kumulativen Zählers ([`RateStage`], PL-100 WP0.14).
/// [`Self::evaluate`] wertet die Regeln nur über das seit der Marke
/// angekommene Delta aus und rückt die Marke danach vor (siehe Moduldoku,
/// Abschnitt „Delta-Auswertung statt Befund-Flut"). Eine neue Instanz
/// beginnt bei [`BufferMark::START`] und wertet im ersten Zyklus alles aus,
/// was der Ring dann hält (z. B. das vor dem ersten Zyklus nachgereichte
/// Landlock-Ereignis).
///
/// # Concurrency
/// Lebt ausschließlich im Sammelthread neben dem `Sentinel`; `&mut self`
/// für jede Auswertung.
///
/// # Examples
/// ```rust,ignore
/// let mut rules = RuleCycle::new(NetworkScope::empty())
///     .with_throttle(FindingThrottle::open(ThrottleConfig::default(), None));
/// let reported = rules.evaluate(sentinel.buffer(), &NullSink, now, &CgroupKids::default(), None);
/// ```
#[derive(Debug)]
pub struct RuleCycle {
    /// Folgemarke des zuletzt ausgewerteten Deltas.
    since: BufferMark,
    /// Erlaubter Netzbereich für [`harw_dod_rules::EgressFlowRule`].
    network_scope: NetworkScope,
    /// Entprellung wiederholter Befunde; `None` meldet jeden Befund.
    throttle: Option<FindingThrottle>,
    /// Seit Prozessstart vor der Auswertung verdrängte Einträge.
    overflow: RingCounters,
    /// Voriger Stand der kumulativen Zähler für die Raten (WP0.14).
    rates: RateStage,
    /// Spool-Schreiber für die Records gemeldeter Befunde (WP0.12);
    /// `None` friert nichts ein.
    spool: Option<SpoolWriter>,
    escalator_spool: Option<EscalatorSpoolWriter>,
    /// Persistierte Listener-Historie für `listener-new` (WP1.6); `None`:
    /// die Regel meldet nichts.
    listener: Option<ListenerState>,
    observer: Option<crate::listener_baseline::Observer>,
    baseline: Option<harw_types::dod_health::ListenerBaseline>,
    /// Regelkonfiguration des Hosts (WP1.6); `None` heißt Vorgaben.
    rule_config: Option<RuleConfig>,
    /// Der laufende Boot für den `dedup_key`; `None`, solange unbekannt.
    boot: Option<String>,
    /// Begrenzt die Journalzeilen gemeldeter Befunde.
    finding_log: FindingLog,
    /// Begrenzt die Warnung über vor der Auswertung verdrängte Einträge.
    ring_log: LogGate,
    /// Begrenzt die Warnung über ein gescheitertes Einfrieren.
    freeze_log: LogGate,
}

impl RuleCycle {
    /// Beginnt eine Auswertung bei [`BufferMark::START`], ohne Throttle und
    /// ohne bekannten Zählerstand.
    ///
    /// # Arguments
    /// - `network_scope` (`NetworkScope`): der erlaubte Netzbereich, meist
    ///   aus [`network_scope_from_profile`].
    #[must_use]
    pub fn new(network_scope: NetworkScope) -> Self {
        Self {
            since: BufferMark::START,
            network_scope,
            throttle: None,
            overflow: RingCounters::default(),
            rates: RateStage::new(),
            spool: None,
            escalator_spool: None,
            listener: None,
            observer: None,
            baseline: None,
            rule_config: None,
            boot: None,
            finding_log: FindingLog::default(),
            ring_log: LogGate::new(),
            freeze_log: LogGate::new(),
        }
    }

    /// Friert ab jetzt jeden gemeldeten Befund mit seinem Beleg-Ausschnitt
    /// ein und übergibt ihn an `spool` (PL-100 WP0.12); der Schreiber endet
    /// mit dieser Auswertung (sein Drop schreibt Eingereihtes fertig).
    ///
    /// # Arguments
    /// - `spool` (`SpoolWriter`): im Betrieb aus
    ///   [`SpoolWriter::open`] (`crate::run`).
    #[must_use]
    pub fn with_spool(mut self, spool: SpoolWriter) -> Self {
        self.spool = Some(spool);
        self
    }

    pub(crate) fn with_escalator_spool(mut self, spool: EscalatorSpoolWriter) -> Self {
        self.escalator_spool = Some(spool);
        self
    }

    /// Entprellt ab jetzt wiederholte Befunde über `throttle` (PL-100
    /// WP0.4).
    ///
    /// # Arguments
    /// - `throttle` (`FindingThrottle`): im Betrieb mit Zustandsdatei unter
    ///   `--home` geöffnet (`crate::build_rule_cycle`).
    #[must_use]
    pub fn with_throttle(mut self, throttle: FindingThrottle) -> Self {
        self.throttle = Some(throttle);
        self
    }

    /// Wertet ab jetzt `listener-new` gegen `listener` aus und lernt nach
    /// jedem Zyklus dessen Listener (PL-100 WP1.6).
    ///
    /// # Arguments
    /// - `listener` (`ListenerState`): im Betrieb unter `--home` geöffnet
    ///   (`crate::build_rule_cycle`).
    #[must_use]
    pub fn with_listener_state(mut self, listener: ListenerState) -> Self {
        self.listener = Some(listener);
        self
    }

    /// Gibt den Regeln ab jetzt `rule_config` (Workspace-Wurzeln,
    /// Home-Verzeichnisse, flüchtiger Portbereich; PL-100 WP1.6) — dieselbe
    /// Konfiguration lernt auch die Listener-Historie.
    ///
    /// # Arguments
    /// - `rule_config` (`RuleConfig`): im Betrieb aus
    ///   `crate::rule_config::build`.
    #[must_use]
    pub fn with_rule_config(mut self, rule_config: RuleConfig) -> Self {
        self.rule_config = Some(rule_config);
        self
    }

    /// Bindet ab jetzt jede `cgroup_kid` im `dedup_key` an `boot`, damit eine
    /// nach einem Neustart des Hosts neu vergebene Cgroup-ID keinen
    /// gespeicherten Schlüssel trifft.
    ///
    /// # Arguments
    /// - `boot` (`String`): im Betrieb die Boot-ID des Kernels, sonst eine
    ///   frische Kennung dieses Prozesses (`crate::run`).
    #[must_use]
    pub(crate) fn with_boot(mut self, boot: String) -> Self {
        self.boot = Some(boot);
        self
    }

    pub(crate) fn observe_listeners(
        &mut self,
        sensor: std::sync::Arc<harw_dod_listener::ListenerSensor>,
        approval: crate::listener_baseline::Approval,
    ) {
        self.observer = Some(crate::listener_baseline::Observer { sensor, approval });
    }

    pub(crate) fn listener_baseline(&self) -> Option<harw_types::dod_health::ListenerBaseline> {
        self.baseline
    }

    /// Der Stand der Listener-Historie für `health.json`.
    ///
    /// # Returns
    /// `None` ohne Historie ([`Self::with_listener_state`] nicht gesetzt).
    #[must_use]
    pub fn listener_health(&self) -> Option<ListenerHistoryHealth> {
        self.listener.as_ref().map(ListenerState::health)
    }

    /// Warum die gespeicherte Listener-Historie beim Start verworfen wurde
    /// (`crate::run` meldet das als `SensorDegraded`).
    #[must_use]
    pub fn listener_load_failure(&self) -> Option<crate::listener_state::LoadFailure> {
        self.listener.as_ref().and_then(ListenerState::load_failure)
    }

    /// Kumulierte Zähler der Einträge, die der Ring verdrängte, bevor die
    /// Regeln sie sahen (für `health.json`, PL-100 WP0.13).
    #[must_use]
    pub const fn ring_counters(&self) -> RingCounters {
        self.overflow
    }

    /// Wertet die Regeln über das Delta seit dem vorigen Aufruf aus und
    /// meldet jeden nicht unterdrückten Befund.
    ///
    /// # Description
    /// Friert über [`EvidenceBuffer::freeze_since`] nur die seit der
    /// gehaltenen Marke angekommenen Einträge ein, leitet über
    /// [`RateStage::derive`] die Raten der kumulativen Zähler dieses Deltas
    /// ab (PL-100 WP0.14), ruft [`report_findings`] mit Delta und Raten auf
    /// und rückt die Marke auf den Zählerstand des Puffers vor.
    /// Verdrängte, nie ausgewertete Einträge werden kumuliert
    /// ([`Self::ring_counters`]) und per `tracing::warn!` gemeldet (nur
    /// Zähler, höchstens stündlich). Scheitert das Einfrieren (praktisch unerreichbar, siehe
    /// `harw_dod_sentinel::error`), wird das Delta mit einer Warnung
    /// übersprungen und die Marke trotzdem vorgerückt: ein dauerhaft nicht
    /// kodierbarer Eintrag soll nicht jede spätere Auswertung blockieren.
    /// Die Regeln sehen die Listener-Historie **vor** diesem Zyklus; erst
    /// danach lernt sie die Listener des Deltas
    /// ([`ListenerState::learn`], mit derselben Regelkonfiguration). Am
    /// Ende schreiben ein vorhandener Throttle und eine vorhandene
    /// Listener-Historie ihren Zustand, wenn fällig.
    ///
    /// # Arguments
    /// - `buffer` (`&EvidenceBuffer`): der Puffer des `Sentinel`
    ///   (`Sentinel::buffer`).
    /// - `sink` (`&dyn TelemetrySink`): siehe [`report_findings`].
    /// - `now` (`jiff::Timestamp`): die injizierte Zeit dieses Zyklus.
    /// - `cgroup_kids` (`&CgroupKids`): Kernel-IDs der in diesem Zyklus
    ///   aufgelösten Cgroups (`crate::drain_external_events`).
    /// - `exporter` (`Option<&mut FindingsExporter>`): siehe
    ///   [`report_findings`].
    ///
    /// # Returns
    /// Die Anzahl in diesem Zyklus gemeldeter (nicht unterdrückter) Befunde.
    ///
    /// # Concurrency
    /// Siehe Typ-Doku.
    pub fn evaluate(
        &mut self,
        buffer: &EvidenceBuffer,
        sink: &dyn TelemetrySink,
        now: Timestamp,
        cgroup_kids: &CgroupKids,
        mut exporter: Option<&mut FindingsExporter>,
    ) -> usize {
        let since = self.since;
        self.since = buffer.mark();
        self.baseline = None;
        let reported = match buffer.freeze_since(since, now) {
            Ok(delta) => {
                if let Some(unlogged) = self.freeze_log.recovered() {
                    tracing::info!(unlogged, "buffer deltas freeze again");
                }
                if delta.events_lost == 0
                    && let Some(observer) = &mut self.observer
                {
                    self.baseline = observer.observe(&delta.evidence.events, now);
                }
                self.overflow.overflow_samples_total = self
                    .overflow
                    .overflow_samples_total
                    .saturating_add(delta.samples_lost);
                self.overflow.overflow_events_total = self
                    .overflow
                    .overflow_events_total
                    .saturating_add(delta.events_lost);
                if delta.samples_lost > 0 || delta.events_lost > 0 {
                    let step = self.ring_log.hit(Instant::now());
                    if step == LogStep::Quiet {
                        tracing::debug!(
                            samples_lost = delta.samples_lost,
                            events_lost = delta.events_lost,
                            "evidence ring still evicts entries before the rules evaluate them"
                        );
                    } else {
                        tracing::warn!(
                            samples_lost = delta.samples_lost,
                            events_lost = delta.events_lost,
                            overflow_samples_total = self.overflow.overflow_samples_total,
                            overflow_events_total = self.overflow.overflow_events_total,
                            occurrences = step.occurrences(),
                            "evidence ring evicted entries before the rules evaluated them"
                        );
                    }
                } else if let Some(unlogged) = self.ring_log.recovered() {
                    tracing::info!(
                        unlogged,
                        "evidence ring keeps every entry until its evaluation again"
                    );
                }
                tracing::debug!(
                    samples = delta.evidence.samples.len(),
                    events = delta.evidence.events.len(),
                    "buffer delta frozen into evidence"
                );
                let rate_samples = self.rates.derive(&delta.evidence.samples);
                // Kontext der Spool-Records: der ganze Ring (Zeiger, keine
                // Kopien); nur mit verfügbarem Spool.
                let ring: Vec<&SecurityEvent> =
                    if self.spool.as_ref().is_some_and(SpoolWriter::is_available)
                        || self.escalator_spool.is_some()
                    {
                        buffer.events().collect()
                    } else {
                        Vec::new()
                    };
                // A rejected persisted baseline is not a trusted first boot.
                // Evaluate the recovered empty baseline before learning this delta.
                if let Some(listener) = self.listener.as_mut() {
                    listener.prepare_for_evaluation(now);
                }
                if let Some(exporter) = exporter.as_deref_mut() {
                    // This is the learned state used by the rule, before
                    // observation of this delta. Never present it as a grant.
                    let revision = self
                        .listener
                        .as_ref()
                        .filter(|listener| {
                            listener.history().is_primed() && !listener.health().is_degraded()
                        })
                        .filter(|_| {
                            delta.events_lost == 0
                                && delta.evidence.events.iter().any(|event| {
                                    matches!(
                                        &event.kind,
                                        harw_dod_signals::EventKind::ListenerOpened { .. }
                                    )
                                })
                        })
                        .and_then(|listener| listener.history().to_json().ok())
                        .map(|bytes| harw_types::ContentDigest::of(&bytes));
                    exporter.listener_history_revision(revision);
                    exporter.listener_baseline(self.baseline);
                }
                let inputs = RuleInputs {
                    listener_history: self.listener.as_ref().map(ListenerState::history),
                    rule_config: self.rule_config.as_ref(),
                    boot: self.boot.as_deref(),
                    ..RuleInputs::scope_only(&self.network_scope)
                };
                let reported = report_findings_with_coverage(
                    sink,
                    &delta.evidence,
                    &rate_samples,
                    now,
                    inputs,
                    cgroup_kids,
                    self.throttle.as_mut(),
                    ReportOutputs {
                        exporter,
                        spool: self.spool.as_ref(),
                        context: &ring,
                        log: Some(&mut self.finding_log),
                    },
                    delta.events_lost == 0,
                    self.escalator_spool.as_ref(),
                );
                // PL-100 WP1.6: erst ausgewertet, dann gelernt — ein neuer
                // Listener wird in seinem ersten Zyklus gemeldet.
                if let Some(listener) = self.listener.as_mut() {
                    listener.learn(&delta.evidence.events, now, self.rule_config.as_ref());
                }
                reported
            }
            Err(error) => {
                let samples_skipped = buffer.samples_since(since).count();
                let events_skipped = buffer.events_since(since).count();
                let step = self.freeze_log.hit(Instant::now());
                if step == LogStep::Quiet {
                    tracing::debug!(
                        error = %error,
                        samples_skipped,
                        events_skipped,
                        "still failing to freeze buffer deltas; skipping this one"
                    );
                } else {
                    tracing::warn!(
                        error = %error,
                        samples_skipped,
                        events_skipped,
                        occurrences = step.occurrences(),
                        "failed to freeze this cycle's buffer delta; skipping it"
                    );
                }
                0
            }
        };
        if let Some(throttle) = self.throttle.as_mut() {
            throttle.persist_if_due(now);
        }
        if let Some(listener) = self.listener.as_mut() {
            listener.persist_if_due(now);
        }
        if let Some(spool) = self.spool.as_ref() {
            // Aufbewahrung des Spools (14 Tage), höchstens jede Minute wirksam.
            spool.tick(now);
        }
        if let Some(spool) = self.escalator_spool.as_ref() {
            spool.tick(now);
        }
        self.finding_log.flush(Instant::now());
        reported
    }
}

/// Wertet die Regeln von [`run_rules_checked`] gegen ein eingefrorenes
/// [`SecurityEvidence`] aus und meldet jeden zertifizierten, nicht
/// unterdrückten Befund.
///
/// # Description
/// Baut einen [`RuleContext`] aus `evidence.samples` samt den daraus
/// abgeleiteten `rate_samples` ([`with_rates`], PL-100 WP0.14),
/// `evidence.events`, den übergebenen `inputs` (Netzbereich,
/// Listener-Historie, Regelkonfiguration) und einer leeren Baseline-Liste
/// (siehe Moduldoku, Abschnitte „Der Netzbereich kommt aus der
/// DoD-Konfiguration" und „Was dieser Kontext (noch) nicht befüllt"), ruft
/// [`run_rules_checked`] darauf auf und zählt jeden zurückgelieferten
/// `Finding<RuleChecked>` in [`SECURITY_FINDING_TOTAL`] auf `sink`
/// (maschinell auswertbar, ohne Freitext im Label — siehe
/// `harw_dod_sentinel::metrics`-Moduldoku, Abschnitt „Keine Inhalte in
/// Labels", dessen Auflage dieses Modul für dieselbe Sink-Instanz
/// übernimmt). Je Befund werden Herkunft und `dedup_key` bestimmt und, mit
/// `throttle`, über [`FindingThrottle::observe`] entschieden, ob er
/// gemeldet oder nur gezählt wird (siehe Moduldoku, „Entprellung
/// wiederholter Befunde"). Ein gemeldeter Befund erscheint auf
/// `tracing::warn!` höchstens als Zeile seiner Regel und Schwere
/// ([`FindingLog`]), nur mit Regel, Schwere und Zählern (siehe Moduldoku,
/// „Journal-Hygiene"), Kennungen und Details auf `debug`; mit Spool wird er samt
/// Beleg-Ausschnitt eingefroren und eingereiht, und er geht als Zeile
/// (Schema v3) an den Export (siehe Moduldoku, „Spool-Record und Export
/// v3").
///
/// # Arguments
/// - `sink` (`&dyn TelemetrySink`): dasselbe Sink-Objekt, über das dieses
///   Binary bereits Sensor-Metriken schreibt (im Betrieb ein
///   [`harw_observe_file::FileSink`]).
/// - `evidence` (`&SecurityEvidence`): der in diesem Zyklus eingefrorene
///   Beleg (im Betrieb das Delta aus [`RuleCycle::evaluate`]), dessen
///   `samples`/`events` gegen die Regeln laufen.
/// - `rate_samples` (`&[HostSample]`): die Raten, die
///   [`crate::rates::RateStage::derive`] aus `evidence.samples` abgeleitet
///   hat; sie laufen hinter den rohen Samples durch die Regeln. `&[]`, wenn
///   es keine gibt.
/// - `now` (`jiff::Timestamp`): dieselbe injizierte Zeit, mit der `evidence`
///   eingefroren wurde — nie die Systemuhr dieser Funktion selbst.
/// - `inputs` ([`RuleInputs`]): erlaubter Netzbereich
///   ([`network_scope_from_profile`]), Listener-Historie vor diesem Zyklus
///   und Regelkonfiguration; dieselben Werte gehen an die Läufe der
///   Attribution. Dazu der Boot für den `dedup_key`.
/// - `cgroup_kids` (`&CgroupKids`): Kernel-IDs der in diesem Zyklus
///   aufgelösten Cgroup-Pfade, für `cgroup_kid` der Herkunft.
/// - `throttle` (`Option<&mut FindingThrottle>`): die Entprellung; `None`
///   meldet jeden Befund (mit `occurrences = 1`).
/// - `outputs` (`ReportOutputs`): Export, Spool-Schreiber und Ring-Kontext;
///   [`ReportOutputs::default`] schreibt nirgendwohin. Ein Export- oder
///   Spoolfehler wird dort gezählt und geloggt und ändert weder
///   Rückgabewert noch Meldung.
///
/// # Returns
/// Die Anzahl gemeldeter (nicht unterdrückter) Befunde. `0` ist der
/// häufigste, unauffällige Fall (siehe Moduldoku, Abschnitt „Ein leerer
/// Regellauf ist kein Fehler") — kein Fehler.
///
/// # Errors
/// Keine — siehe Moduldoku.
///
/// # Concurrency
/// Siehe Moduldoku.
///
/// # Examples
/// ```rust
/// use harw_dod_signals::SecurityEvidence;
/// use harw_observe::NullSink;
/// use jiff::Timestamp;
///
/// # fn main() -> Result<(), harw_dod_signals::SignalsError> {
/// let evidence = SecurityEvidence::capture(vec![], vec![], Timestamp::UNIX_EPOCH)?;
/// let reported = harw_sentinel::findings::report_findings(
///     &NullSink,
///     &evidence,
///     &[],
///     Timestamp::UNIX_EPOCH,
///     harw_sentinel::findings::RuleInputs::scope_only(&harw_authority::NetworkScope::empty()),
///     &harw_sentinel::cgroup_resolve::CgroupKids::default(),
///     None,
///     harw_sentinel::findings::ReportOutputs::default(),
/// );
/// assert_eq!(reported, 0);
/// # Ok(())
/// # }
/// ```
// Acht Eingänge eines Zyklus, keiner davon ableitbar; die Ausgabewege sind
// bereits in `ReportOutputs` gebündelt.
#[allow(clippy::too_many_arguments)]
pub fn report_findings(
    sink: &dyn TelemetrySink,
    evidence: &SecurityEvidence,
    rate_samples: &[HostSample],
    now: Timestamp,
    inputs: RuleInputs<'_>,
    cgroup_kids: &CgroupKids,
    throttle: Option<&mut FindingThrottle>,
    outputs: ReportOutputs<'_>,
) -> usize {
    report_findings_with_coverage(
        sink,
        evidence,
        rate_samples,
        now,
        inputs,
        cgroup_kids,
        throttle,
        outputs,
        true,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn report_findings_with_coverage(
    sink: &dyn TelemetrySink,
    evidence: &SecurityEvidence,
    rate_samples: &[HostSample],
    now: Timestamp,
    inputs: RuleInputs<'_>,
    cgroup_kids: &CgroupKids,
    mut throttle: Option<&mut FindingThrottle>,
    mut outputs: ReportOutputs<'_>,
    coverage_intact: bool,
    escalator_spool: Option<&EscalatorSpoolWriter>,
) -> usize {
    let samples = with_rates(&evidence.samples, rate_samples);
    let ctx = inputs.context(now, &samples, &evidence.events);

    let findings = run_rules_checked(&ctx);
    if findings.is_empty() {
        return 0;
    }
    let scopes = attribute_scopes(&findings, &evidence.events, now, inputs);
    let provenance = attribute_provenance(&findings, &evidence.events, now, inputs, cgroup_kids);
    let mut call_log = FindingLog::default();
    let finding_log = outputs.log.take().unwrap_or(&mut call_log);

    let mut reported = 0_usize;
    for (
        (finding, finding_scope),
        Provenance {
            origin,
            triggers,
            complete,
            facts,
        },
    ) in findings.iter().zip(&scopes).zip(&provenance)
    {
        sink.record(
            &SECURITY_FINDING_TOTAL,
            MetricValue::Count(1),
            &[
                (RULE_LABEL, FieldValue::Str(finding.rule_id())),
                (
                    KIND_LABEL,
                    FieldValue::Str(finding_kind_label(finding.kind())),
                ),
            ],
        );
        let dedup_key = origin.dedup_key(finding.rule_id(), inputs.boot);
        let decision = match throttle.as_deref_mut() {
            Some(throttle) => throttle.observe(
                dedup_key,
                finding.hardness(),
                finding.severity(),
                finding.observed_at(),
                now,
            ),
            None => ThrottleDecision::unthrottled(dedup_key, finding.observed_at()),
        };
        let stamp = decision.stamp;
        let ThrottleVerdict::Emit(reason) = decision.verdict else {
            sink.record(
                &SECURITY_FINDING_SUPPRESSED_TOTAL,
                MetricValue::Count(1),
                &[],
            );
            tracing::debug!(
                finding_id = finding.id().as_str(),
                rule_id = finding.rule_id(),
                dedup_key = %stamp.dedup_key,
                occurrences = stamp.occurrences,
                "repeated security finding counted within its cooldown, not reported"
            );
            continue;
        };
        // Journal-Hygiene (WP0.6, PL-100 WP1.6): auf `warn` nur Regel,
        // Schwere und Zähler — Zusammenfassungen tragen escapte Pfade samt
        // Kontonamen (`/home/<name>/…`), Kennungen gehören zum Detail. Nur die
        // Textzeile ist begrenzt; Telemetrie, Export und Spool sind es nicht.
        finding_log.note(
            finding.rule_id(),
            finding.severity(),
            stamp.occurrences,
            Instant::now(),
        );
        tracing::debug!(
            finding_id = finding.id().as_str(),
            rule_id = finding.rule_id(),
            kind = finding_kind_label(finding.kind()),
            hardness = ?finding.hardness(),
            dedup_key = %stamp.dedup_key,
            first_seen = %stamp.first_seen,
            reason = reason.label(),
            summary = ?finding.summary(),
            scope = ?finding_scope.as_deref(),
            uid = ?origin.uid,
            cgroup_kid = ?origin.cgroup_kid,
            several_sources = origin.several_sources,
            "security rule finding detail"
        );
        let trigger_events: Vec<&SecurityEvent> = triggers
            .iter()
            .filter_map(|index| evidence.events.get(*index))
            .collect();
        let complete = coverage_intact && *complete && trigger_events.len() == triggers.len();
        let attested = complete
            && origin.cgroup_kid.is_some_and(|kid| {
                trigger_events
                    .iter()
                    .all(|event| cgroup_kids.attests(event, kid))
            });
        let record_digest = spool_record(
            outputs.spool,
            escalator_spool,
            finding,
            &trigger_events,
            outputs.context,
            now,
            attested.then_some(origin),
        );
        // Export v3 (PL-100 WP0.12): Stempel, Herkunft, Record und Karte.
        if let Some(exporter) = outputs.exporter.as_deref_mut() {
            let card = EvidenceCard::from_events(&trigger_events);
            let dispatch = complete
                .then(|| DispatchOrigin::from_events(&trigger_events))
                .flatten();
            let origin_facts = facts
                .clone()
                .map(|facts| facts.with_several_sources(origin.several_sources));
            let fields = LineFields {
                scope: finding_scope.as_deref(),
                cgroup_kid: origin.cgroup_kid,
                record_digest,
                evidence_card: card.as_ref(),
                dispatch: dispatch.as_ref(),
                origin: origin_facts.as_ref(),
                ..LineFields::of(finding, stamp)
            };
            if attested {
                exporter.export_bound(sink, &fields, true);
            } else {
                exporter.export(sink, &fields);
            }
        }
        reported = reported.saturating_add(1);
    }

    reported
}

/// Friert `finding` mit seinem Beleg-Ausschnitt ein und reiht den Record
/// beim Spool-Schreiber ein (PL-100 WP0.12).
///
/// # Description
/// Ausschnitt: `triggers` plus die jüngsten höchstens
/// [`MAX_CONTEXT_EVENTS`] Ereignisse aus `ring`, die kein auslösendes sind
/// ([`slice_record_with_trigger_coverage`], Grenze [`SpoolWriter::max_record_bytes`]). Ein
/// Record, der schon beim Zuschneiden scheitert, wird beim Schreiber
/// gezählt (`RecordTooLarge` und andere; `health.json`).
///
/// # Returns
/// Den Record-Digest, wenn der Record eingereiht wurde; sonst `None` (kein
/// Spool, zu groß, Warteschlange voll).
fn spool_record(
    spool: Option<&SpoolWriter>,
    escalator_spool: Option<&EscalatorSpoolWriter>,
    finding: &harw_dod_rules::Finding<harw_dod_rules::RuleChecked>,
    triggers: &[&SecurityEvent],
    ring: &[&SecurityEvent],
    now: Timestamp,
    complete_origin: Option<&FindingOrigin>,
) -> Option<ContentDigest> {
    let spool = spool.filter(|spool| spool.is_available());
    let escalator_spool = escalator_spool.filter(|_| complete_origin.is_some());
    let max_record_bytes = spool
        .map(SpoolWriter::max_record_bytes)
        .or_else(|| escalator_spool.map(EscalatorSpoolWriter::max_record_bytes))?;
    let mut trigger_events: Vec<SecurityEvent> = triggers.iter().copied().cloned().collect();
    // Materialize the independently witnessed kernel ID in the trigger prefix.
    let complete = complete_origin.is_some_and(|origin| {
        let Some((uid, kid)) = origin.uid.zip(origin.cgroup_kid) else {
            return false;
        };
        let Some(raw) = harw_dod_signals::Actor::raw_cgroup(kid) else {
            return false;
        };
        if trigger_events
            .iter()
            .any(|event| event.actor.as_ref().is_none_or(|actor| actor.uid != uid))
        {
            return false;
        }
        for actor in trigger_events
            .iter_mut()
            .filter_map(|event| event.actor.as_mut())
        {
            actor.cgroup = Some(raw.clone());
        }
        true
    });
    let mut context: Vec<SecurityEvent> = ring
        .iter()
        .rev()
        .copied()
        .filter(|event| !triggers.contains(event))
        .take(MAX_CONTEXT_EVENTS)
        .cloned()
        .collect();
    // Jüngste zuerst gesammelt; der Record trägt sie in Ring-Reihenfolge.
    context.reverse();
    match slice_record_with_trigger_coverage(
        finding,
        &trigger_events,
        &context,
        now,
        max_record_bytes,
        complete,
    ) {
        Ok(record) => {
            let digest = record.digest();
            if let Some(escalator_spool) = escalator_spool {
                escalator_spool.submit(&record);
            }
            spool.and_then(|spool| spool.submit(record).then_some(digest))
        }
        Err(error) => {
            if let Some(spool) = spool {
                spool.note_rejected(&error);
            }
            tracing::debug!(
                finding_id = finding.id().as_str(),
                error = %error,
                "security finding not spooled; exported without record_digest"
            );
            None
        }
    }
}

/// What makes two findings of different rule runs the same finding.
///
/// The kind enters as its [`finding_kind_label`], so the tuple is `Ord` and
/// can key a `BTreeMap` ([`attribute_provenance`]).
type FindingSignature = (
    &'static str,
    &'static str,
    Severity,
    Hardness,
    Timestamp,
    String,
);

/// The [`FindingSignature`] of one finding of either rule run.
macro_rules! signature_of {
    ($finding:expr) => {{
        let finding = $finding;
        (
            finding.rule_id(),
            finding_kind_label(finding.kind()),
            finding.severity(),
            finding.hardness(),
            finding.observed_at(),
            finding.summary().to_owned(),
        )
    }};
}

/// Origin of a finding plus the delta indices of its triggering events.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Provenance {
    /// What all triggering events share ([`FindingOrigin`]).
    origin: FindingOrigin,
    /// Indices into the delta's events whose single-event run produces the
    /// finding's signature, in delta order, at most [`MAX_TRIGGER_EVENTS`].
    triggers: Vec<usize>,
    /// Whether this bounded trigger list covers the whole unambiguous set.
    complete: bool,
    /// What ALL matching events share for the exported `origin`, also beyond
    /// [`MAX_TRIGGER_EVENTS`]; `None` without a matching event.
    facts: Option<ExportOrigin>,
}

impl Provenance {
    /// What one triggering event contributes.
    fn of_event(origin: &FindingOrigin, facts: &ExportOrigin, index: usize) -> Self {
        Self {
            origin: origin.clone(),
            triggers: vec![index],
            complete: true,
            facts: Some(facts.clone()),
        }
    }

    /// Merges a further triggering event at delta `index`. Beyond
    /// [`MAX_TRIGGER_EVENTS`] it only counts into the origin and the facts,
    /// and the set is no longer complete.
    fn add_event(
        &mut self,
        origin: &FindingOrigin,
        facts: &ExportOrigin,
        index: usize,
        summary: &str,
    ) {
        self.origin.merge(origin, summary);
        if let Some(shared) = self.facts.as_mut() {
            shared.merge(facts);
        }
        if self.triggers.last() == Some(&index) {
            return;
        }
        if self.triggers.len() < MAX_TRIGGER_EVENTS {
            self.triggers.push(index);
        } else {
            self.complete = false;
        }
    }
}

/// The single-event matches of one signature.
struct Matches {
    /// How often the full run is expected to produce the signature: every
    /// matching event, for listeners every distinct key.
    count: usize,
    /// The listener keys already counted.
    listeners: BTreeSet<ListenerKey>,
    /// What the matching events share.
    provenance: Provenance,
}

/// Splits the new listeners of one owner the way [`ListenerNewRule`] does.
#[derive(Default)]
struct OwnerListeners {
    /// The first [`ListenerNewRule::MAX_FINDINGS_PER_OWNER`] distinct keys;
    /// each has its own finding.
    individual: BTreeSet<ListenerKey>,
    /// The events of every later key, behind the owner's collective finding.
    collective: Option<Provenance>,
}

impl OwnerListeners {
    /// Records the new listener `key` seen at delta `index`.
    fn add(
        &mut self,
        key: ListenerKey,
        origin: &FindingOrigin,
        facts: &ExportOrigin,
        index: usize,
    ) {
        if self.individual.contains(&key) {
            return;
        }
        if self.individual.len() < ListenerNewRule::MAX_FINDINGS_PER_OWNER {
            self.individual.insert(key);
            return;
        }
        match self.collective.as_mut() {
            Some(pooled) => {
                pooled.add_event(
                    origin,
                    facts,
                    index,
                    &ListenerNewRule::collective_summary(key.owner),
                );
            }
            None => self.collective = Some(Provenance::of_event(origin, facts, index)),
        }
    }
}

/// Derives the [`Provenance`] of each finding (see the module
/// documentation, "Entprellung wiederholter Befunde" and "Spool-Record und
/// Export v3").
///
/// # Description
/// Runs the rules once per single event of the delta and pools the origin
/// of every event under each signature it produces, keeping only what all
/// those events share ([`FindingOrigin::merge`]), together with the indices
/// of those events (the triggering events, at most [`MAX_TRIGGER_EVENTS`]).
/// A finding of the full run takes the pooled origin and triggers of its
/// signature; when the full run produces that signature more often or less
/// often than the single-event runs do (a sample finding, or a rule
/// combining several events), its `uid` and `cgroup_kid` stay empty. The
/// facts of the exported `origin` are pooled the same way over every matching
/// event and withheld when the full run has findings beyond those events.
/// Listener events count once per distinct [`ListenerKey`], as the rule
/// reports them; all of them are still triggering events.
///
/// The collective `listener-new` finding of an owner matches no single
/// event. It takes the pooled origin and triggers of the events the rule
/// folded into it, and keeps the digest of its summary as subject. Any other
/// finding without a single-event match has that subject too, and no
/// triggering events.
///
/// # Returns
/// One entry per element of `findings`, in the same order.
fn attribute_provenance(
    findings: &[harw_dod_rules::Finding<harw_dod_rules::RuleChecked>],
    events: &[SecurityEvent],
    now: Timestamp,
    inputs: RuleInputs<'_>,
    cgroup_kids: &CgroupKids,
) -> Vec<Provenance> {
    let listener_rule = ListenerNewRule.id();
    let mut pool: BTreeMap<FindingSignature, Matches> = BTreeMap::new();
    let mut owners: BTreeMap<ListenerOwner, OwnerListeners> = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        let ctx = inputs.context(now, &[], std::slice::from_ref(event));
        let raws = run_rules(&ctx);
        if raws.is_empty() {
            continue;
        }
        let origin = FindingOrigin::of_event(event, cgroup_kids);
        let facts = ExportOrigin::of_event(event);
        // The same key the rule and the learning step derive.
        let listener = ListenerKey::from_event(event, inputs.rule_config);
        if let Some(key) = listener
            && raws.iter().any(|raw| raw.rule_id() == listener_rule)
        {
            owners
                .entry(key.owner)
                .or_default()
                .add(key, &origin, &facts, index);
        }
        for raw in &raws {
            match pool.entry(signature_of!(raw)) {
                Entry::Occupied(mut slot) => {
                    let matches = slot.get_mut();
                    if listener.is_none_or(|key| matches.listeners.insert(key)) {
                        matches.count = matches.count.saturating_add(1);
                    }
                    matches
                        .provenance
                        .add_event(&origin, &facts, index, raw.summary());
                }
                Entry::Vacant(slot) => {
                    slot.insert(Matches {
                        count: 1,
                        listeners: listener.into_iter().collect(),
                        provenance: Provenance::of_event(&origin, &facts, index),
                    });
                }
            }
        }
    }
    // The members were compared by their own subjects; the finding itself is
    // about the owner, so its subject is the digest of its summary.
    let collectives: BTreeMap<String, Provenance> = owners
        .into_iter()
        .filter_map(|(owner, listeners)| {
            let mut provenance = listeners.collective?;
            let summary = ListenerNewRule::collective_summary(owner);
            provenance.origin.subject = CoarseSubject::of_summary(&summary);
            Some((summary, provenance))
        })
        .collect();

    let signatures: Vec<FindingSignature> = findings
        .iter()
        .map(|finding| signature_of!(finding))
        .collect();
    let mut in_full_run: BTreeMap<&FindingSignature, usize> = BTreeMap::new();
    for signature in &signatures {
        let count = in_full_run.entry(signature).or_insert(0);
        *count = count.saturating_add(1);
    }
    signatures
        .iter()
        .zip(findings)
        .map(|(signature, finding)| match pool.get(signature) {
            Some(matches) => {
                let mut provenance = matches.provenance.clone();
                let in_full_run = in_full_run.get(signature).copied().unwrap_or(0);
                if in_full_run != matches.count {
                    provenance.origin.uid = None;
                    provenance.origin.cgroup_kid = None;
                    provenance.complete = false;
                }
                // Some of these findings have a source outside the matching
                // events; with fewer findings the shared facts stay true.
                if in_full_run > matches.count {
                    provenance.facts = None;
                }
                provenance
            }
            None => collectives
                .get(finding.summary())
                .filter(|_| finding.rule_id() == listener_rule)
                .cloned()
                .unwrap_or_else(|| Provenance {
                    origin: FindingOrigin::unattributed(finding.summary()),
                    triggers: Vec::new(),
                    complete: false,
                    facts: None,
                }),
        })
        .collect()
}

/// Only the [`FindingOrigin`] of each finding ([`attribute_provenance`]).
#[cfg(test)]
fn attribute_origins(
    findings: &[harw_dod_rules::Finding<harw_dod_rules::RuleChecked>],
    events: &[SecurityEvent],
    now: Timestamp,
    network_scope: &NetworkScope,
    cgroup_kids: &CgroupKids,
) -> Vec<FindingOrigin> {
    attribute_provenance(
        findings,
        events,
        now,
        RuleInputs::scope_only(network_scope),
        cgroup_kids,
    )
    .into_iter()
    .map(|provenance| provenance.origin)
    .collect()
}

/// Derives the optional cgroup `scope` of each finding (see the module
/// documentation, "Cgroup attribution of a finding").
///
/// # Description
/// A signature that occurs `k` times in the full run is attributed only
/// when the per-cgroup runs produce it exactly `k` times, all under one
/// cgroup path; then every one of those `k` findings gets that path.
/// Any other count or more than one path makes the signature ambiguous,
/// and every finding with it gets `None`.
///
/// # Returns
/// One entry per element of `findings`, in the same order.
fn attribute_scopes(
    findings: &[harw_dod_rules::Finding<harw_dod_rules::RuleChecked>],
    events: &[SecurityEvent],
    now: Timestamp,
    inputs: RuleInputs<'_>,
) -> Vec<Option<String>> {
    let mut groups: std::collections::BTreeMap<&str, Vec<SecurityEvent>> =
        std::collections::BTreeMap::new();
    for event in events {
        let cgroup = event
            .actor
            .as_ref()
            .and_then(|actor| actor.cgroup.as_ref())
            .map(harw_types::CgroupId::as_str)
            .filter(|path| path.starts_with('/'));
        if let Some(path) = cgroup {
            groups.entry(path).or_default().push(event.clone());
        }
    }
    if groups.is_empty() {
        return vec![None; findings.len()];
    }

    let mut pool: Vec<(FindingSignature, &str)> = Vec::new();
    for (path, group_events) in &groups {
        let ctx = inputs.context(now, &[], group_events);
        for raw in run_rules(&ctx) {
            pool.push((signature_of!(&raw), path));
        }
    }

    let signatures: Vec<FindingSignature> = findings
        .iter()
        .map(|finding| signature_of!(finding))
        .collect();
    signatures
        .iter()
        .map(|signature| {
            let in_full_run = signatures
                .iter()
                .filter(|other| *other == signature)
                .count();
            let mut matches = pool
                .iter()
                .filter(|(candidate, _)| candidate == signature)
                .map(|(_, path)| *path);
            let first = matches.next()?;
            let mut in_pool = 1_usize;
            for path in matches {
                if path != first {
                    return None;
                }
                in_pool = in_pool.saturating_add(1);
            }
            (in_pool == in_full_run).then(|| first.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::throttle::ThrottleConfig;
    use harw_dod_signals::{DriftSeverity, EventKind, SecurityEvent};
    use harw_types::SensorId;

    fn structure_drift_event() -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("workspace-drift-0"),
            observed_at: Timestamp::UNIX_EPOCH,
            actor: None,
            kind: EventKind::StructureDrift {
                severity: DriftSeverity::Medium,
                detail: "neues Workspace-Member: harw-example".to_owned(),
            },
        }
    }

    /// Der wichtigste Test dieses Knotens: die Regeln (`run_rules_checked`)
    /// werden tatsächlich von einem Produktionspfad aufgerufen (`report_findings`, das
    /// `crate::poll_once` jeden Zyklus aufruft) — nicht nur aus einem
    /// Doctest oder einem Test innerhalb von `harw-dod-rules` selbst.
    #[test]
    fn test_report_findings_calls_run_rules_from_a_production_path() -> TestResult {
        let evidence =
            SecurityEvidence::capture(vec![], vec![structure_drift_event()], Timestamp::UNIX_EPOCH)
                .map_err(ctx("well-formed content always encodes"))?;

        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs::default(),
        );

        assert_eq!(
            reported, 1,
            "the structure-drift event must trigger exactly one finding"
        );
        Ok(())
    }

    #[test]
    fn truncated_trigger_evidence_cannot_export_complete_dispatch_attribution() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let mut events = vec![structure_drift_event(); MAX_TRIGGER_EVENTS];
        let mut different_source = structure_drift_event();
        different_source.sensor = SensorId::from_str("workspace-drift-0001");
        events.push(different_source);
        let evidence = SecurityEvidence::capture(vec![], events, Timestamp::UNIX_EPOCH)
            .map_err(ctx("capture trigger set"))?;
        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs {
                exporter: Some(&mut exporter),
                ..ReportOutputs::default()
            },
        );
        assert_eq!(reported, MAX_TRIGGER_EVENTS + 1);
        let contents = std::fs::read_to_string(path).map_err(ctx("read export"))?;
        assert_eq!(contents.lines().count(), reported);
        for line in contents.lines() {
            let row =
                serde_json::from_str::<serde_json::Value>(line).map_err(ctx("decode export"))?;
            assert_eq!(row["schema_version"], 3);
            assert!(row.get("dispatch").is_none());
            // Ereignis 65 stammt von einem anderen Sensor.
            assert!(row["origin"].get("sensor").is_none());
            assert_eq!(row["origin"]["several_sources"], true);
        }
        Ok(())
    }

    /// Mehr Auslöser, als gemerkt werden: keine Dispatch-Zuordnung, aber der
    /// gemeinsame Sensor steht in der Zeile.
    #[test]
    fn a_truncated_trigger_set_from_one_sensor_still_names_the_sensor() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let events = vec![structure_drift_event(); MAX_TRIGGER_EVENTS + 1];
        let evidence = SecurityEvidence::capture(vec![], events, Timestamp::UNIX_EPOCH)
            .map_err(ctx("capture trigger set"))?;
        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs {
                exporter: Some(&mut exporter),
                ..ReportOutputs::default()
            },
        );
        assert_eq!(reported, MAX_TRIGGER_EVENTS + 1);
        let contents = std::fs::read_to_string(path).map_err(ctx("read export"))?;
        assert_eq!(contents.lines().count(), reported);
        for line in contents.lines() {
            let row =
                serde_json::from_str::<serde_json::Value>(line).map_err(ctx("decode export"))?;
            assert!(row.get("dispatch").is_none());
            assert_eq!(
                row["origin"],
                serde_json::json!({"sensor": "workspace-drift-0"})
            );
        }
        Ok(())
    }

    #[test]
    fn test_report_findings_with_an_empty_buffer_yields_neither_finding_nor_panic() -> TestResult {
        let evidence = SecurityEvidence::capture(vec![], vec![], Timestamp::UNIX_EPOCH)
            .map_err(ctx("empty content always encodes"))?;

        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs::default(),
        );

        assert_eq!(
            reported, 0,
            "an empty evidence buffer must report zero findings, not an error"
        );
        Ok(())
    }

    #[test]
    fn test_report_findings_writes_one_export_line_per_finding() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let evidence =
            SecurityEvidence::capture(vec![], vec![structure_drift_event()], Timestamp::UNIX_EPOCH)
                .map_err(ctx("well-formed content always encodes"))?;

        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs {
                exporter: Some(&mut exporter),
                ..ReportOutputs::default()
            },
        );

        assert_eq!(reported, 1);
        assert_eq!(exporter.written(), 1);
        let text = std::fs::read_to_string(&path).map_err(ctx("read export"))?;
        let value: serde_json::Value =
            serde_json::from_str(text.trim_end()).map_err(ctx("json line"))?;
        assert_eq!(value["rule_id"], "structure-drift");
        assert_eq!(value["host"], "host-a");
        Ok(())
    }

    fn drift_in(cgroup: Option<&str>, detail: &str) -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("probe-bpf-0"),
            observed_at: Timestamp::UNIX_EPOCH,
            actor: Some(harw_dod_signals::Actor {
                uid: 1000,
                auid: None,
                cgroup: cgroup.map(harw_types::CgroupId::from_str),
                process: None,
            }),
            kind: EventKind::StructureDrift {
                severity: DriftSeverity::Medium,
                detail: detail.to_owned(),
            },
        }
    }

    #[test]
    fn test_findings_carry_the_scope_of_their_resolved_cgroup_only() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let events = vec![
            drift_in(Some("/sys/fs/cgroup/harw.slice/harw-job-1"), "job one"),
            drift_in(None, "unattributed"),
            // Ein nicht aufgelöster Rohwert ist kein Pfad und bekommt keinen Scope.
            drift_in(Some("cgroup-id:42"), "raw id"),
            drift_in(Some("/sys/fs/cgroup/harw.slice/harw-job-2"), "job two"),
        ];
        let evidence = SecurityEvidence::capture(vec![], events, Timestamp::UNIX_EPOCH)
            .map_err(ctx("well-formed content always encodes"))?;

        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs {
                exporter: Some(&mut exporter),
                ..ReportOutputs::default()
            },
        );
        assert_eq!(reported, 4);

        let text = std::fs::read_to_string(&path).map_err(ctx("read export"))?;
        let mut scopes = Vec::new();
        for line in text.lines() {
            let value: serde_json::Value = serde_json::from_str(line).map_err(ctx("json line"))?;
            assert!(matches!(value["schema_version"].as_u64(), Some(3 | 4)));
            scopes.push((
                value["summary"].as_str().map(str::to_owned),
                value
                    .get("scope")
                    .and_then(|s| s.as_str())
                    .map(str::to_owned),
            ));
        }
        let expect = |summary: &str, scope: Option<&str>| {
            (Some(summary.to_owned()), scope.map(str::to_owned))
        };
        assert_eq!(
            scopes,
            vec![
                expect("job one", Some("/sys/fs/cgroup/harw.slice/harw-job-1")),
                expect("unattributed", None),
                expect("raw id", None),
                expect("job two", Some("/sys/fs/cgroup/harw.slice/harw-job-2")),
            ]
        );
        Ok(())
    }

    fn scopes_of(events: Vec<SecurityEvent>) -> TestResult<Vec<Option<String>>> {
        let evidence = SecurityEvidence::capture(vec![], events.clone(), Timestamp::UNIX_EPOCH)
            .map_err(ctx("well-formed content always encodes"))?;
        let scope = NetworkScope::empty();
        let ctx_full = RuleContext {
            now: Timestamp::UNIX_EPOCH,
            samples: &evidence.samples,
            events: &evidence.events,
            baselines: &[],
            network_scope: &scope,
            listener_history: None,
            rule_config: None,
        };
        let findings = run_rules_checked(&ctx_full);
        Ok(attribute_scopes(
            &findings,
            &events,
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&scope),
        ))
    }

    #[test]
    fn test_identical_findings_with_an_unattributed_source_get_no_scope() -> TestResult {
        let scopes = scopes_of(vec![
            drift_in(None, "same"),
            drift_in(Some("/sys/fs/cgroup/harw-job-1"), "same"),
        ])?;
        assert_eq!(
            scopes,
            vec![None, None],
            "which of the identical findings stems from the cgroup is unknown"
        );
        Ok(())
    }

    #[test]
    fn test_identical_findings_from_two_cgroups_get_no_scope() -> TestResult {
        let scopes = scopes_of(vec![
            drift_in(Some("/sys/fs/cgroup/harw-job-2"), "same"),
            drift_in(Some("/sys/fs/cgroup/harw-job-1"), "same"),
            drift_in(Some("/sys/fs/cgroup/harw-job-1"), "distinct"),
        ])?;
        assert_eq!(
            scopes,
            vec![None, None, Some("/sys/fs/cgroup/harw-job-1".to_owned())],
            "a signature two cgroups produce is ambiguous; a unique one is not"
        );
        Ok(())
    }

    #[test]
    fn test_identical_findings_from_one_cgroup_all_get_its_scope() -> TestResult {
        let job = "/sys/fs/cgroup/harw-job-1";
        let scopes = scopes_of(vec![
            drift_in(Some(job), "same"),
            drift_in(Some(job), "same"),
        ])?;
        assert_eq!(scopes, vec![Some(job.to_owned()), Some(job.to_owned())]);
        Ok(())
    }

    fn egress_event(destination: &str, port: u16) -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("probe-bpf-0"),
            observed_at: Timestamp::UNIX_EPOCH,
            actor: None,
            kind: EventKind::EgressFlow {
                destination: destination.to_owned(),
                port,
            },
        }
    }

    fn profile_with_cidrs(cidrs: &str) -> TestResult<ResolvedObservationProfile> {
        let config = harw_dod_config::Config::from_toml(&format!(
            "schema_version = 1\nmode = \"observe\"\nactive_profile = \"host\"\n\n\
             [profiles.host]\nscope = \"host\"\nsensors = [\"exec\", \"tcp-connect\"]\n\
             egress_allow_cidrs = {cidrs}\n"
        ))
        .map_err(ctx("valid DoD config"))?;
        config.resolve_active().map_err(ctx("active profile"))
    }

    fn checked_sum(total: usize, more: usize) -> TestResult<usize> {
        total
            .checked_add(more)
            .ok_or(crate::test_support::TestError::Missing(
                "finding count overflow",
            ))
    }

    /// Flut-Regressionstest (PL-100 WP0.1, Tor I9): N Zyklen über einen
    /// unveränderten Ring melden jedes auslösende Ereignis genau einmal.
    #[test]
    fn test_n_cycles_over_a_constant_ring_report_each_triggering_event_once() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let mut buffer = EvidenceBuffer::new(16, 16);
        buffer.push_event(structure_drift_event());
        buffer.push_event(egress_event("198.51.100.5", 443));
        let mut rules = RuleCycle::new(NetworkScope::empty());

        let mut reported = 0_usize;
        for _ in 0..25 {
            let cycle = rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                Timestamp::UNIX_EPOCH,
                &CgroupKids::default(),
                Some(&mut exporter),
            );
            reported = checked_sum(reported, cycle)?;
        }
        assert_eq!(
            reported, 2,
            "one finding per triggering event, not per cycle"
        );
        assert_eq!(exporter.written(), 2);
        assert_eq!(buffer.event_len(), 2, "the ring stays the context store");

        // Ein neues Ereignis löst genau einen weiteren Befund aus.
        buffer.push_event(egress_event("198.51.100.6", 8443));
        for _ in 0..25 {
            let cycle = rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                Timestamp::UNIX_EPOCH,
                &CgroupKids::default(),
                Some(&mut exporter),
            );
            reported = checked_sum(reported, cycle)?;
        }
        assert_eq!(reported, 3);
        let text = std::fs::read_to_string(&path).map_err(ctx("read export"))?;
        assert_eq!(text.lines().count(), 3);
        Ok(())
    }

    #[test]
    fn test_rule_cycle_evaluates_events_evicted_from_view_only_once() {
        // Mehr Ankünfte als Kapazität: nur die gehaltenen werden ausgewertet,
        // und auch die nur einmal.
        let mut buffer = EvidenceBuffer::new(2, 2);
        let mut rules = RuleCycle::new(NetworkScope::empty());
        for port in 1..=5 {
            buffer.push_event(egress_event("198.51.100.5", port));
        }
        let first = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        let second = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(first, 2);
        assert_eq!(second, 0);
    }

    #[test]
    fn test_attribution_runs_over_the_delta_only() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let job = "/sys/fs/cgroup/harw-job-1";
        let mut buffer = EvidenceBuffer::new(16, 16);
        buffer.push_event(drift_in(Some(job), "same"));
        let mut rules = RuleCycle::new(NetworkScope::empty());
        rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            Some(&mut exporter),
        );
        // Dieselbe Signatur aus einer anderen cgroup im nächsten Zyklus: über
        // den ganzen Ring wäre sie mehrdeutig, über das Delta ist sie es nicht.
        buffer.push_event(drift_in(Some("/sys/fs/cgroup/harw-job-2"), "same"));
        rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            Some(&mut exporter),
        );

        let text = std::fs::read_to_string(&path).map_err(ctx("read export"))?;
        let mut scopes = Vec::new();
        for line in text.lines() {
            let value: serde_json::Value = serde_json::from_str(line).map_err(ctx("json line"))?;
            scopes.push(
                value
                    .get("scope")
                    .and_then(|s| s.as_str())
                    .map(str::to_owned),
            );
        }
        assert_eq!(
            scopes,
            vec![
                Some(job.to_owned()),
                Some("/sys/fs/cgroup/harw-job-2".to_owned())
            ]
        );
        Ok(())
    }

    #[test]
    fn test_network_scope_without_profile_is_empty() {
        assert!(network_scope_from_profile(None).is_empty());
    }

    #[test]
    fn test_network_scope_with_an_empty_allowlist_stays_empty() -> TestResult {
        let profile = profile_with_cidrs("[]")?;
        assert!(network_scope_from_profile(Some(&profile)).is_empty());
        Ok(())
    }

    #[test]
    fn test_network_scope_is_built_from_the_configured_cidrs() -> TestResult {
        let profile = profile_with_cidrs(r#"["203.0.113.0/24", "2001:db8::/32"]"#)?;
        let scope = network_scope_from_profile(Some(&profile));
        assert_eq!(scope.targets().count(), 2);
        let inside = "203.0.113.7"
            .parse::<std::net::IpAddr>()
            .map_err(ctx("ipv4 literal"))?;
        let inside_v6 = "2001:db8::1"
            .parse::<std::net::IpAddr>()
            .map_err(ctx("ipv6 literal"))?;
        let outside = "198.51.100.5"
            .parse::<std::net::IpAddr>()
            .map_err(ctx("ipv4 literal"))?;
        assert!(scope.allows_addr(inside));
        assert!(scope.allows_addr(inside_v6));
        assert!(!scope.allows_addr(outside));
        Ok(())
    }

    /// PL-100 WP0.3: ein Fluss in eine erlaubte CIDR erzeugt keinen Befund,
    /// einer außerhalb genau einen.
    #[test]
    fn test_egress_into_an_allowed_cidr_yields_no_finding() -> TestResult {
        let profile = profile_with_cidrs(r#"["203.0.113.0/24"]"#)?;
        let mut buffer = EvidenceBuffer::new(8, 8);
        buffer.push_event(egress_event("203.0.113.7", 443));
        buffer.push_event(egress_event("203.0.113.200", 22));
        let mut rules = RuleCycle::new(network_scope_from_profile(Some(&profile)));
        let allowed = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(
            allowed, 0,
            "flows into the configured allowlist are not findings"
        );

        buffer.push_event(egress_event("198.51.100.5", 443));
        let outside = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(outside, 1);
        Ok(())
    }

    #[test]
    fn test_finding_kind_label_is_exhaustive_and_stable() {
        assert_eq!(
            finding_kind_label(FindingKind::RuleTriggered),
            "rule-triggered"
        );
        assert_eq!(finding_kind_label(FindingKind::Anomaly), "anomaly");
    }

    fn at(secs: i64) -> TestResult<Timestamp> {
        Timestamp::from_second(secs).map_err(ctx("timestamp"))
    }

    fn egress_from(uid: Option<u32>, destination: &str, port: u16) -> SecurityEvent {
        SecurityEvent {
            actor: uid.map(|uid| harw_dod_signals::Actor {
                uid,
                auid: None,
                cgroup: None,
                process: None,
            }),
            ..egress_event(destination, port)
        }
    }

    fn throttled_cycle(cooldown_secs: u64) -> RuleCycle {
        RuleCycle::new(NetworkScope::empty()).with_throttle(FindingThrottle::open(
            ThrottleConfig::with_cooldown_secs(cooldown_secs),
            None,
        ))
    }

    /// PL-100 WP0.4: Wiederholungen aus demselben /24 an denselben Port
    /// werden innerhalb der Abklingzeit nur gezählt, danach erneut gemeldet.
    #[test]
    fn test_throttle_reports_a_repeated_egress_once_per_cooldown() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path, host);
        let mut buffer = EvidenceBuffer::new(64, 64);
        let mut rules = throttled_cycle(600);

        let mut reported = 0_usize;
        for (second, destination) in [
            (0, "198.51.100.5"),
            (5, "198.51.100.77"),
            (10, "198.51.100.5"),
        ] {
            buffer.push_event(egress_from(Some(1000), destination, 443));
            let cycle = rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                at(second)?,
                &CgroupKids::default(),
                Some(&mut exporter),
            );
            reported = checked_sum(reported, cycle)?;
        }
        assert_eq!(reported, 1, "same uid, same /24, same port: one report");
        assert_eq!(exporter.written(), 1);

        buffer.push_event(egress_from(Some(1000), "198.51.100.9", 443));
        let late = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            at(700)?,
            &CgroupKids::default(),
            Some(&mut exporter),
        );
        assert_eq!(late, 1, "the cooldown elapsed");
        assert_eq!(exporter.written(), 2);
        Ok(())
    }

    /// Ein Sentinel-Start über dem gespeicherten Zustand `state` im Boot
    /// `boot`: ein Zyklus zur Zeit `second` mit einem Befund aus der rohen
    /// Cgroup 42 (Port 443) und einem ohne Cgroup (Port 8443).
    fn start_in_boot(
        state: &std::path::Path,
        export: &std::path::Path,
        boot: &str,
        second: i64,
    ) -> TestResult<usize> {
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(export.to_path_buf(), host);
        let mut rules = RuleCycle::new(NetworkScope::empty())
            .with_throttle(FindingThrottle::open(
                ThrottleConfig::with_cooldown_secs(600),
                Some(state.to_path_buf()),
            ))
            .with_boot(boot.to_owned());
        let mut in_cgroup = egress_from(Some(1000), "198.51.100.5", 443);
        if let Some(actor) = in_cgroup.actor.as_mut() {
            actor.cgroup = harw_dod_signals::Actor::raw_cgroup(42);
        }
        let without_cgroup = egress_from(Some(1000), "198.51.100.5", 8443);
        let mut buffer = EvidenceBuffer::new(16, 16);
        for mut event in [in_cgroup, without_cgroup] {
            event.observed_at = at(second)?;
            buffer.push_event(event);
        }
        Ok(rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            at(second)?,
            &CgroupKids::default(),
            Some(&mut exporter),
        ))
    }

    /// Eine nach einem Neustart des Hosts neu vergebene Cgroup-ID trifft
    /// keinen gespeicherten Schlüssel; Befunde ohne Cgroup bleiben entprellt.
    #[test]
    fn test_a_reused_cgroup_id_is_reported_again_after_a_reboot() -> TestResult {
        const BOOT_A: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        const BOOT_B: &str = "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d";
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let state = dir.path().join(crate::throttle::DEFAULT_STATE_FILE_NAME);
        let export = |name: &str| dir.path().join(name);

        // Gemeldet, also schreibt `persist_if_due` den Zustand sofort.
        let first = start_in_boot(&state, &export("first.jsonl"), BOOT_A, 0)?;
        assert_eq!(first, 2, "both findings are new");
        assert!(state.exists(), "the state was persisted");

        // Der erste Schreibversuch eines neuen Throttles ist immer fällig.
        let same_boot = start_in_boot(&state, &export("same.jsonl"), BOOT_A, 100)?;
        assert_eq!(same_boot, 0, "a process restart keeps both suppressed");

        let after_reboot = export("reboot.jsonl");
        let reported = start_in_boot(&state, &after_reboot, BOOT_B, 200)?;
        assert_eq!(reported, 1, "only the finding with a cgroup id");
        let line = only_line(&after_reboot)?;
        assert_eq!(line["cgroup_kid"], 42);
        assert_eq!(line["occurrences"], 1, "no inherited count");
        assert_eq!(
            line["first_seen"], line["observed_at"],
            "no inherited first_seen"
        );
        Ok(())
    }

    #[test]
    fn test_throttle_keeps_new_ports_and_other_uids_apart() -> TestResult {
        let mut buffer = EvidenceBuffer::new(64, 64);
        let mut rules = throttled_cycle(600);
        buffer.push_event(egress_from(Some(1000), "198.51.100.5", 443));
        buffer.push_event(egress_from(Some(1000), "198.51.100.5", 8443));
        buffer.push_event(egress_from(Some(1001), "198.51.100.5", 443));
        buffer.push_event(egress_from(Some(1000), "198.51.100.6", 443));
        let reported = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            at(0)?,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(
            reported, 3,
            "a new port and another uid are new keys; the same /24 is not"
        );
        Ok(())
    }

    /// Zählt nur die Metrik unterdrückter Befunde.
    #[derive(Debug, Default)]
    struct SuppressedCounter(std::sync::atomic::AtomicU64);

    impl TelemetrySink for SuppressedCounter {
        fn record(
            &self,
            key: &harw_observe::MetricKey,
            _value: MetricValue,
            _labels: &[(harw_observe::FieldName, FieldValue)],
        ) {
            if key.name == SECURITY_FINDING_SUPPRESSED_TOTAL.name {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }

        fn flush(&self) {}

        fn name(&self) -> &'static str {
            "suppressed-counter"
        }
    }

    #[test]
    fn test_suppressed_repeats_are_counted_in_their_metric() -> TestResult {
        let sink = SuppressedCounter::default();
        let mut buffer = EvidenceBuffer::new(64, 64);
        let mut rules = throttled_cycle(600);
        for _ in 0..3 {
            buffer.push_event(egress_from(None, "198.51.100.5", 443));
        }
        let reported = rules.evaluate(&buffer, &sink, at(0)?, &CgroupKids::default(), None);
        assert_eq!(reported, 1);
        assert_eq!(sink.0.load(std::sync::atomic::Ordering::Relaxed), 2);
        Ok(())
    }

    fn checked_findings(
        events: &[SecurityEvent],
    ) -> TestResult<Vec<harw_dod_rules::Finding<harw_dod_rules::RuleChecked>>> {
        let evidence = SecurityEvidence::capture(vec![], events.to_vec(), Timestamp::UNIX_EPOCH)
            .map_err(ctx("well-formed content always encodes"))?;
        let scope = NetworkScope::empty();
        let ctx_full = RuleContext {
            now: Timestamp::UNIX_EPOCH,
            samples: &evidence.samples,
            events: &evidence.events,
            baselines: &[],
            network_scope: &scope,
            listener_history: None,
            rule_config: None,
        };
        Ok(run_rules_checked(&ctx_full))
    }

    #[test]
    fn test_origin_carries_uid_and_the_cgroup_kid_of_the_cycle() -> TestResult {
        let job = "/sys/fs/cgroup/harw.slice/harw-job-1";
        let mut kids = CgroupKids::default();
        kids.record(job, 4_242);
        let mut raw = drift_in(None, "raw id");
        if let Some(actor) = raw.actor.as_mut() {
            actor.cgroup = harw_dod_signals::Actor::raw_cgroup(77);
        }
        let events = vec![
            drift_in(Some(job), "job one"),
            drift_in(None, "no cgroup"),
            raw,
        ];
        let findings = checked_findings(&events)?;
        let origins = attribute_origins(
            &findings,
            &events,
            Timestamp::UNIX_EPOCH,
            &NetworkScope::empty(),
            &kids,
        );
        let ids: Vec<(Option<u32>, Option<u64>)> = origins
            .iter()
            .map(|origin| (origin.uid, origin.cgroup_kid))
            .collect();
        assert_eq!(
            ids,
            vec![
                (Some(1000), Some(4_242)),
                (Some(1000), None),
                (Some(1000), Some(77))
            ]
        );
        let first_event = events.first().ok_or(TestError::Missing("first event"))?;
        let first_origin = origins.first().ok_or(TestError::Missing("first origin"))?;
        assert_eq!(first_origin.subject, CoarseSubject::of_event(first_event));
        Ok(())
    }

    #[test]
    fn test_identical_findings_from_two_uids_keep_only_the_shared_subject() -> TestResult {
        let mut other = drift_in(None, "same");
        if let Some(actor) = other.actor.as_mut() {
            actor.uid = 1001;
        }
        let events = vec![drift_in(None, "same"), other];
        let findings = checked_findings(&events)?;
        let origins = attribute_origins(
            &findings,
            &events,
            Timestamp::UNIX_EPOCH,
            &NetworkScope::empty(),
            &CgroupKids::default(),
        );
        let first_event = events.first().ok_or(TestError::Missing("first event"))?;
        let expected = FindingOrigin {
            uid: None,
            cgroup_kid: None,
            subject: CoarseSubject::of_event(first_event),
            several_sources: true,
        };
        assert_eq!(origins, vec![expected.clone(), expected]);
        Ok(())
    }

    #[test]
    fn test_a_finding_without_a_single_event_match_keys_on_its_summary() -> TestResult {
        let findings = checked_findings(&[structure_drift_event()])?;
        let origins = attribute_origins(
            &findings,
            &[],
            Timestamp::UNIX_EPOCH,
            &NetworkScope::empty(),
            &CgroupKids::default(),
        );
        let finding = findings.first().ok_or(TestError::Missing("finding"))?;
        assert_eq!(
            origins,
            vec![FindingOrigin {
                uid: None,
                cgroup_kid: None,
                subject: CoarseSubject::of_summary(finding.summary()),
                several_sources: false,
            }]
        );
        Ok(())
    }

    #[test]
    fn test_ring_counters_accumulate_entries_lost_before_evaluation() {
        let mut buffer = EvidenceBuffer::new(2, 2);
        let mut rules = RuleCycle::new(NetworkScope::empty());
        for port in 1..=5 {
            buffer.push_event(egress_event("198.51.100.5", port));
        }
        rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(
            rules.ring_counters(),
            RingCounters {
                overflow_samples_total: 0,
                overflow_events_total: 3,
            }
        );
        for port in 6..=8 {
            buffer.push_event(egress_event("198.51.100.5", port));
        }
        rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(rules.ring_counters().overflow_events_total, 4);
    }

    fn user_jiffies(secs: i64, value: f64) -> TestResult<HostSample> {
        Ok(HostSample {
            sensor: SensorId::from_str("cpu-0"),
            observed_at: at(secs)?,
            metric: std::borrow::Cow::Borrowed("user_jiffies"),
            value,
        })
    }

    /// PL-100 WP0.14: `evaluate` gibt jedes Sample des Deltas genau einmal an
    /// die Ratenstufe; ihr Zustand trägt danach den neuesten Zählerstand.
    #[test]
    fn test_evaluate_feeds_each_delta_sample_into_the_rate_stage_once() -> TestResult {
        let mut buffer = EvidenceBuffer::new(16, 16);
        let mut rules = RuleCycle::new(NetworkScope::empty());
        buffer.push_sample(user_jiffies(0, 100.0)?);
        let first = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            at(0)?,
            &CgroupKids::default(),
            None,
        );
        buffer.push_sample(user_jiffies(5, 600.0)?);
        // Zwei Zyklen über denselben Ring: das Delta des zweiten ist leer.
        for now in [5, 6] {
            let reported = rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                at(now)?,
                &CgroupKids::default(),
                None,
            );
            assert_eq!(reported, 0, "rates alone trigger no finding");
        }
        assert_eq!(first, 0);
        assert_eq!(rules.rates.tracked(), 1);

        // Bezugspunkt ist das Sample bei t = 5 s (600): (1600 − 600) / 5 s.
        // Vom Sample bei 0 s aus wären es (1600 − 100) / 10 s = 150.
        let rates = rules.rates.derive(&[user_jiffies(10, 1_600.0)?]);
        let rate = rates
            .first()
            .ok_or(TestError::Missing("rate from the stage state"))?;
        assert_eq!(rate.metric, "user_jiffies.rate");
        assert!((rate.value - 200.0).abs() < 1e-9, "rate {}", rate.value);
        Ok(())
    }

    /// Ohne Baselines wertet keine Regel Samples aus: Raten im Kontext
    /// erzeugen keinen Befund (kein neuer Flutweg, Tor I9).
    #[test]
    fn test_rate_samples_in_the_rule_context_trigger_no_finding_without_baselines() -> TestResult {
        let evidence = SecurityEvidence::capture(
            vec![user_jiffies(5, 600.0)?],
            vec![structure_drift_event()],
            Timestamp::UNIX_EPOCH,
        )
        .map_err(ctx("well-formed content always encodes"))?;
        let rate = HostSample {
            metric: std::borrow::Cow::Borrowed("user_jiffies.rate"),
            value: 100.0,
            ..user_jiffies(5, 0.0)?
        };

        let reported = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[rate],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
            None,
            ReportOutputs::default(),
        );
        assert_eq!(reported, 1, "only the drift event reports");
        Ok(())
    }

    #[test]
    fn test_event_kind_counts_name_kinds_only() {
        let counts = event_kind_counts(&[
            egress_event("198.51.100.5", 443),
            egress_event("198.51.100.6", 80),
            structure_drift_event(),
        ]);
        assert_eq!(counts.get("egress-flow"), Some(&2));
        assert_eq!(counts.get("structure-drift"), Some(&1));
        assert_eq!(counts.len(), 2);
    }

    /// Sammelt die formatierte `tracing`-Ausgabe eines Tests.
    #[derive(Debug, Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("capture lock poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn text(&self) -> TestResult<String> {
            let bytes = self
                .0
                .lock()
                .map_err(|_| TestError::Missing("capture lock"))?
                .clone();
            String::from_utf8(bytes).map_err(ctx("utf-8 log output"))
        }
    }

    /// PL-100 WP0.6: auf `warn` stehen keine Ziele, Pfade oder
    /// Zusammenfassungen, nur Kennungen.
    #[test]
    fn test_warn_level_names_no_destination_path_or_summary() -> TestResult {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let evidence = SecurityEvidence::capture(
            vec![],
            vec![
                egress_event("198.51.100.5", 443),
                drift_in(
                    Some("/sys/fs/cgroup/harw-job-1"),
                    "drift at /etc/secret-file",
                ),
            ],
            Timestamp::UNIX_EPOCH,
        )
        .map_err(ctx("well-formed content always encodes"))?;

        let reported = tracing::subscriber::with_default(subscriber, || {
            report_findings(
                &harw_observe::NullSink,
                &evidence,
                &[],
                Timestamp::UNIX_EPOCH,
                RuleInputs::scope_only(&NetworkScope::empty()),
                &CgroupKids::default(),
                None,
                ReportOutputs::default(),
            )
        });

        assert_eq!(reported, 2);
        let text = captured.text()?;
        assert!(text.contains("security rule finding"), "{text}");
        assert!(text.contains("egress-flow"), "{text}");
        for leaked in [
            "198.51.100.5",
            "/etc/secret-file",
            "harw-job-1",
            "outside the allowed",
        ] {
            assert!(!text.contains(leaked), "{leaked} reached warn: {text}");
        }
        Ok(())
    }

    // --- Spool-Record und Export v3 (PL-100 WP0.12) ------------------------

    fn listener_event(port: u16) -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("listener-0"),
            observed_at: Timestamp::UNIX_EPOCH,
            actor: None,
            kind: EventKind::ListenerOpened {
                port,
                endpoint: None,
            },
        }
    }

    fn egress_by_process(uid: u32) -> SecurityEvent {
        SecurityEvent {
            actor: Some(harw_dod_signals::Actor {
                uid,
                auid: None,
                cgroup: None,
                process: Some(harw_dod_signals::ProcessContext {
                    pid: 4_711,
                    ppid: Some(1),
                    comm: Some("curl".to_owned()),
                    euid: Some(uid),
                    start_boottime_ns: None,
                }),
            }),
            ..egress_event("198.51.100.5", 443)
        }
    }

    /// Ein Spool-Schreiber über `<dir>/spool` mit den Grenzen des Sentinels.
    fn spool_writer_in(dir: &std::path::Path) -> TestResult<SpoolWriter> {
        let spool_dir = dir.join(crate::spool_writer::SPOOL_DIR_NAME);
        crate::spool_writer::prepare_spool_dir(&spool_dir).map_err(ctx("spool dir"))?;
        let spool = harw_dod_sentinel::spool::FindingSpool::open_with_limits(
            &spool_dir,
            crate::spool_writer::sentinel_limits(),
        )
        .map_err(ctx("open spool"))?;
        SpoolWriter::spawn(spool, crate::spool_writer::QUEUE_CAPACITY).map_err(ctx("spawn"))
    }

    fn only_line(path: &std::path::Path) -> TestResult<serde_json::Value> {
        let text = std::fs::read_to_string(path).map_err(ctx("read export"))?;
        let mut lines = text.lines();
        let line = lines.next().ok_or(TestError::Missing("export line"))?;
        if lines.next().is_some() {
            return Err(TestError::Unexpected("more than one export line".into()));
        }
        serde_json::from_str(line).map_err(ctx("json line"))
    }

    /// PL-100 WP0.12: ein gemeldeter Befund landet mit Beleg-Ausschnitt
    /// (Auslöser + Kontext des Rings) im Spool, und seine Exportzeile trägt
    /// den Digest dieses Records samt Stempel und `evidence_card`.
    #[test]
    fn test_a_reported_finding_is_spooled_and_its_digest_exported() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        let config = harw_types::ContentDigest::of(b"configured profile");
        exporter.fixture_boot(BOOT);
        exporter.bind_config(config);
        let writer = spool_writer_in(dir.path())?;
        let stats = writer.stats();
        use harw_dod_sentinel::spool::{FindingSpool, VerifiedSpoolReader};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let shared_path = dir.path().join("escalator-spool");
        std::fs::create_dir(&shared_path).map_err(ctx("shared directory"))?;
        std::fs::set_permissions(&shared_path, std::fs::Permissions::from_mode(0o2750))
            .map_err(ctx("shared directory mode"))?;
        let owner = std::fs::metadata(&shared_path).map_err(ctx("shared directory stat"))?;
        let shared = FindingSpool::open_provisioned_shared(
            &shared_path,
            crate::spool_writer::sentinel_limits(),
            owner.uid(),
            owner.gid(),
        )
        .map_err(ctx("shared spool"))?;
        let shared_writer =
            EscalatorSpoolWriter::spawn(shared, 4).map_err(ctx("spawn shared writer"))?;
        let mut rules = RuleCycle::new(NetworkScope::empty())
            .with_spool(writer)
            .with_escalator_spool(shared_writer);
        let mut buffer = EvidenceBuffer::new(16, 16);
        buffer.push_event(listener_event(8080));
        buffer.push_event(listener_event(8081));
        let mut trigger = egress_by_process(1000);
        let cgroup_path = "/sys/fs/cgroup/harw.slice/job";
        if let Some(actor) = trigger.actor.as_mut() {
            if let Some(process) = actor.process.as_mut() {
                process.start_boottime_ns = Some(123_456);
            }
            actor.cgroup =
                Some(harw_types::CgroupId::try_from_str(cgroup_path).map_err(ctx("cgroup"))?);
        }
        let mut kids = CgroupKids::default();
        kids.record(cgroup_path, 42);
        assert!(
            !kids.attests(&trigger, 42),
            "a matching path alone cannot attest an event"
        );
        kids.record_probe_event(&trigger, 42);
        assert!(kids.attests(&trigger, 42));
        let mut ambiguous = kids.clone();
        ambiguous.record(cgroup_path, 77);
        assert!(!ambiguous.attests(&trigger, 42));
        let mut unrelated = trigger.clone();
        if let Some(actor) = unrelated.actor.as_mut() {
            actor.uid = 1001;
        }
        assert!(!kids.attests(&unrelated, 42));
        buffer.push_event(trigger.clone());
        if let Some(actor) = trigger.actor.as_mut() {
            actor.cgroup = harw_dod_signals::Actor::raw_cgroup(42);
        }

        let reported = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &kids,
            Some(&mut exporter),
        );
        assert_eq!(reported, 1, "only the egress flow is a finding");
        // Der Drop des Schreibers schreibt alles Eingereihte fertig.
        drop(rules);
        let counters = stats.snapshot();
        assert_eq!((counters.enqueued_total, counters.written_total), (1, 1));

        let spool = harw_dod_sentinel::spool::FindingSpool::open(
            &dir.path().join(crate::spool_writer::SPOOL_DIR_NAME),
        )
        .map_err(ctx("reopen spool"))?;
        let (entries, _) = spool.page(None, 10).map_err(ctx("page"))?;
        let entry = entries
            .first()
            .ok_or(TestError::Missing("spooled record"))?;
        let record = entry
            .record
            .as_ref()
            .map_err(|error| TestError::Unexpected(error.to_string()))?;
        let shared = FindingSpool::open_provisioned_shared(
            &shared_path,
            crate::spool_writer::sentinel_limits(),
            owner.uid(),
            owner.gid(),
        )
        .map_err(ctx("read shared spool IDs"))?;
        let (shared_entries, _) = shared.page(None, 10).map_err(ctx("page shared spool"))?;
        let id = &shared_entries
            .first()
            .ok_or(TestError::Missing("shared receipt"))?
            .id;
        assert_eq!(id.digest(), record.digest());
        let reader = VerifiedSpoolReader::open(&shared_path, owner.uid(), owner.gid())
            .map_err(ctx("verified Escalator reader"))?;
        assert_eq!(
            reader.get(id).map_err(ctx("get shared receipt"))?.as_ref(),
            Some(record),
        );
        let events = &record.evidence().events;
        assert_eq!(
            record
                .complete_trigger_origin()
                .map(|origin| origin.cgroup_kid()),
            Some(42)
        );
        assert_eq!(
            events.as_slice(),
            [trigger, listener_event(8080), listener_event(8081)].as_slice(),
            "trigger first, then the ring context in ring order"
        );

        let line = only_line(&path)?;
        assert_eq!(line["schema_version"], 4);
        let observed = harw_dod_client::findings::parse_finding_line(&line.to_string())
            .ok_or(TestError::Missing("parsed observation"))?;
        assert_eq!(observed.config_digest, Some(config));
        assert_eq!(observed.scope_boot.as_deref(), Some(BOOT));
        assert!(observed.process_identity().is_some());
        assert_eq!(
            line["evidence_card"]["process"]["start_boottime_ns"],
            123_456
        );
        assert_eq!(line["dispatch"]["uid"], 1000);
        assert_eq!(line["dispatch"]["loopback"], false);
        assert!(
            line["dispatch"]["sensor"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(line["record_digest"], record.digest().to_string());
        assert_eq!(line["finding_id"], record.finding_id().as_str());
        assert_eq!(line["seq"], 1);
        assert_eq!(line["kind"], "rule_triggered");
        assert_eq!(line["hardness"], "observed");
        assert_eq!(line["occurrences"], 1);
        assert_eq!(line["scope_obfuscated"], false);
        assert_eq!(
            line["dedup_key"].as_str().map(str::len),
            Some(crate::throttle::DEDUP_KEY_BYTES * 2)
        );
        let card = &line["evidence_card"];
        assert_eq!(card["event_counts"]["egress-flow"], 1);
        assert_eq!(card["uid"], 1000);
        assert_eq!(card["destination"], "198.51.100.5:443");
        assert_eq!(card["process"]["pid"], 4_711);
        assert_eq!(card["process"]["comm"], "curl");
        Ok(())
    }

    #[test]
    fn test_suppressed_repeats_produce_no_spool_record() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let writer = spool_writer_in(dir.path())?;
        let stats = writer.stats();
        let mut rules = throttled_cycle(600).with_spool(writer);
        let mut buffer = EvidenceBuffer::new(64, 64);
        for _ in 0..3 {
            buffer.push_event(egress_by_process(1000));
        }
        let reported = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            at(0)?,
            &CgroupKids::default(),
            None,
        );
        assert_eq!(reported, 1);
        drop(rules);
        assert_eq!(stats.snapshot().written_total, 1, "one record per report");
        Ok(())
    }

    #[test]
    fn test_without_a_usable_spool_the_line_has_no_record_digest() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let writer = SpoolWriter::unavailable();
        let stats = writer.stats();
        let mut rules = RuleCycle::new(NetworkScope::empty()).with_spool(writer);
        let mut buffer = EvidenceBuffer::new(16, 16);
        buffer.push_event(egress_by_process(1000));
        let reported = rules.evaluate(
            &buffer,
            &harw_observe::NullSink,
            Timestamp::UNIX_EPOCH,
            &CgroupKids::default(),
            Some(&mut exporter),
        );
        assert_eq!(reported, 1, "the finding is reported anyway");
        let line = only_line(&path)?;
        assert!(line.get("record_digest").is_none());
        assert_eq!(line["evidence_card"]["uid"], 1000);
        assert_eq!(stats.snapshot().enqueued_total, 0);
        Ok(())
    }

    fn provenance_of(events: &[SecurityEvent]) -> TestResult<Vec<Provenance>> {
        let findings = checked_findings(events)?;
        Ok(attribute_provenance(
            &findings,
            events,
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&NetworkScope::empty()),
            &CgroupKids::default(),
        ))
    }

    #[test]
    fn test_triggers_are_the_single_event_matches_of_each_finding() -> TestResult {
        let distinct = provenance_of(&[
            drift_in(None, "first"),
            listener_event(8080),
            drift_in(None, "second"),
        ])?;
        let triggers: Vec<Vec<usize>> = distinct.into_iter().map(|p| p.triggers).collect();
        assert_eq!(triggers, vec![vec![0], vec![2]]);

        let identical = provenance_of(&[drift_in(None, "same"), drift_in(None, "same")])?;
        let triggers: Vec<Vec<usize>> = identical.into_iter().map(|p| p.triggers).collect();
        assert_eq!(triggers, vec![vec![0, 1], vec![0, 1]]);
        Ok(())
    }

    #[test]
    fn test_triggers_per_finding_are_capped() -> TestResult {
        let events: Vec<SecurityEvent> = (0..MAX_TRIGGER_EVENTS + 6)
            .map(|_| drift_in(None, "flood"))
            .collect();
        let provenance = provenance_of(&events)?;
        assert_eq!(provenance.len(), events.len());
        assert!(
            provenance
                .iter()
                .all(|p| p.triggers.len() == MAX_TRIGGER_EVENTS)
        );
        Ok(())
    }

    // --- Listener-Historie, Regelkonfiguration, Kardinalität (WP1.6) ------

    /// Die `rule_id`-Werte von [`SECURITY_FINDING_TOTAL`]: genau die Regeln
    /// von [`harw_dod_rules::run_rules_checked`] (sortiert).
    const RULE_IDS: [&str; 7] = [
        "baseline-deviation",
        "egress-flow",
        "exec-writable-path",
        "listener-new",
        "persistence-write",
        "sensor-degraded",
        "structure-drift",
    ];

    /// Die deklarierte Kardinalität deckt genau die Regeln des Laufs mal die
    /// zwei Befundarten ab.
    #[test]
    fn test_finding_metric_cardinality_covers_the_seven_rules() -> TestResult {
        let rules: [&dyn harw_dod_rules::Rule; 7] = [
            &harw_dod_rules::BaselineDeviationRule,
            &harw_dod_rules::EgressFlowRule,
            &harw_dod_rules::ExecWritablePathRule,
            &harw_dod_rules::ListenerNewRule,
            &harw_dod_rules::PersistenceWriteRule,
            &harw_dod_rules::SensorDegradedRule,
            &harw_dod_rules::StructureDriftRule,
        ];
        let mut ids: Vec<&str> = rules.iter().map(|rule| rule.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids, RULE_IDS.to_vec());
        let kinds = [FindingKind::RuleTriggered, FindingKind::Anomaly].map(finding_kind_label);
        let combinations = RULE_IDS
            .len()
            .checked_mul(kinds.len())
            .ok_or(TestError::Missing("combination count"))?;
        assert_eq!(
            SECURITY_FINDING_TOTAL.cardinality,
            harw_observe::Cardinality::Bounded(
                u32::try_from(combinations).map_err(ctx("bounded cardinality"))?
            )
        );
        assert_eq!(combinations, 14);
        Ok(())
    }

    /// Eine Auswertung mit Listener-Historie im Speicher und
    /// Vorgabe-Konfiguration, die jeden Befund exportiert.
    fn listener_cycle() -> RuleCycle {
        RuleCycle::new(NetworkScope::empty())
            .with_listener_state(ListenerState::open(None))
            .with_rule_config(RuleConfig::new())
    }

    /// Die `rule_id`s der Exportzeilen in `path`.
    fn exported_rules(path: &std::path::Path) -> TestResult<Vec<String>> {
        let text = std::fs::read_to_string(path).map_err(ctx("read export"))?;
        text.lines()
            .map(|line| {
                let value: serde_json::Value =
                    serde_json::from_str(line).map_err(ctx("json line"))?;
                value
                    .get("rule_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .ok_or(TestError::Missing("rule_id"))
            })
            .collect()
    }

    /// PL-100 WP1.6: der erste Zyklus lernt still (Lernzyklus), danach
    /// meldet `listener-new` einen neuen Listener genau in seinem ersten
    /// Zyklus — die Regeln sehen die Historie vor dem Zyklus, gelernt wird
    /// danach.
    #[test]
    fn test_listener_new_reports_a_new_listener_once_after_the_learning_cycle() -> TestResult {
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let mut buffer = EvidenceBuffer::new(64, 64);
        let mut rules = listener_cycle();
        let mut cycle = |buffer: &EvidenceBuffer, exporter: &mut FindingsExporter, secs| {
            at(secs).map(|now| {
                rules.evaluate(
                    buffer,
                    &harw_observe::NullSink,
                    now,
                    &CgroupKids::default(),
                    Some(exporter),
                )
            })
        };

        buffer.push_event(listener_event(22));
        assert_eq!(cycle(&buffer, &mut exporter, 0)?, 0, "the learning cycle");

        buffer.push_event(listener_event(22));
        buffer.push_event(listener_event(4444));
        assert_eq!(cycle(&buffer, &mut exporter, 5)?, 1, "only the new port");

        buffer.push_event(listener_event(22));
        buffer.push_event(listener_event(4444));
        assert_eq!(cycle(&buffer, &mut exporter, 10)?, 0, "4444 was learned");

        assert_eq!(exported_rules(&path)?, vec!["listener-new".to_owned()]);
        let health = rules
            .listener_health()
            .ok_or(TestError::Missing("listener health"))?;
        assert!(health.primed);
        assert_eq!(health.keys, 2);
        assert!(!health.is_degraded());
        Ok(())
    }

    /// Ohne Listener-Historie bleibt `listener-new` stumm (kein Lernen, kein
    /// Befund) — so bleiben die übrigen Tests dieses Moduls unverändert.
    #[test]
    fn test_without_a_listener_history_listener_new_stays_silent() -> TestResult {
        let mut buffer = EvidenceBuffer::new(64, 64);
        let mut rules = RuleCycle::new(NetworkScope::empty());
        for secs in [0, 5] {
            buffer.push_event(listener_event(4444));
            let reported = rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                at(secs)?,
                &CgroupKids::default(),
                None,
            );
            assert_eq!(reported, 0);
        }
        assert!(rules.listener_health().is_none());
        Ok(())
    }

    fn exec_event(path: &str) -> SecurityEvent {
        SecurityEvent {
            sensor: SensorId::from_str("probe-bpf-0"),
            observed_at: Timestamp::UNIX_EPOCH,
            actor: None,
            kind: EventKind::ProcessExec {
                path: path.to_owned(),
                argv_digest: ContentDigest::of(b"argv"),
            },
        }
    }

    /// PL-100 WP1.6: die Regelkonfiguration erreicht die Pfadregeln — ein
    /// Start unter der konfigurierten Workspace-Wurzel ist nur mit ihr ein
    /// Befund, ein Schreiben unter einem konfigurierten Home nur mit ihr.
    #[test]
    fn test_rule_config_reaches_the_path_rules() -> TestResult {
        let config = RuleConfig::new()
            .with_workspace_root(std::path::Path::new("/srv/agents/ws"))
            .map_err(ctx("workspace root"))?
            .with_home_dir(std::path::Path::new("/srv/homes/corp/alice"))
            .map_err(ctx("home dir"))?;
        let events = vec![
            exec_event("/srv/agents/ws/target/debug/tool"),
            SecurityEvent {
                sensor: SensorId::from_str("probe-fs-0"),
                observed_at: Timestamp::UNIX_EPOCH,
                actor: None,
                kind: EventKind::FileWrite {
                    path: "/srv/homes/corp/alice/.bashrc".to_owned(),
                },
            },
        ];
        let evidence = SecurityEvidence::capture(vec![], events, Timestamp::UNIX_EPOCH)
            .map_err(ctx("well-formed content always encodes"))?;
        let scope = NetworkScope::empty();

        let without = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs::scope_only(&scope),
            &CgroupKids::default(),
            None,
            ReportOutputs::default(),
        );
        assert_eq!(without, 0, "neither location is known without the config");

        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let with = report_findings(
            &harw_observe::NullSink,
            &evidence,
            &[],
            Timestamp::UNIX_EPOCH,
            RuleInputs {
                rule_config: Some(&config),
                ..RuleInputs::scope_only(&scope)
            },
            &CgroupKids::default(),
            None,
            ReportOutputs {
                exporter: Some(&mut exporter),
                ..ReportOutputs::default()
            },
        );
        assert_eq!(with, 2);
        let mut rules = exported_rules(&path)?;
        rules.sort_unstable();
        assert_eq!(
            rules,
            vec![
                "exec-writable-path".to_owned(),
                "persistence-write".to_owned()
            ]
        );
        Ok(())
    }

    /// PL-100 WP1.6: der Attributionslauf je Ereignis bekommt dieselbe
    /// Historie — ein `listener-new`-Befund behält Auslöser und `uid`.
    #[test]
    fn test_listener_findings_keep_their_provenance() -> TestResult {
        let mut history = ListenerHistory::new();
        history.observe(&[listener_event(22)], Timestamp::UNIX_EPOCH);
        let mut owned = listener_event(4444);
        owned.actor = Some(harw_dod_signals::Actor {
            uid: 1000,
            auid: None,
            cgroup: None,
            process: None,
        });
        let events = vec![listener_event(22), owned];
        let evidence = SecurityEvidence::capture(vec![], events.clone(), Timestamp::UNIX_EPOCH)
            .map_err(ctx("well-formed content always encodes"))?;
        let scope = NetworkScope::empty();
        let inputs = RuleInputs {
            listener_history: Some(&history),
            ..RuleInputs::scope_only(&scope)
        };
        let ctx_full = inputs.context(Timestamp::UNIX_EPOCH, &evidence.samples, &evidence.events);
        let findings = run_rules_checked(&ctx_full);
        assert_eq!(findings.len(), 1, "only the new listener");
        let provenance = attribute_provenance(
            &findings,
            &events,
            Timestamp::UNIX_EPOCH,
            inputs,
            &CgroupKids::default(),
        );
        let first = provenance.first().ok_or(TestError::Missing("provenance"))?;
        assert_eq!(first.triggers, vec![1]);
        assert_eq!(first.origin.uid, Some(1000));
        Ok(())
    }

    /// Ein Listener mit Endpunkt und auflösbarem Benutzer.
    fn bound_listener(port: u16, address: &str, uid: u32) -> TestResult<SecurityEvent> {
        Ok(SecurityEvent {
            actor: Some(harw_dod_signals::Actor {
                uid,
                auid: None,
                cgroup: None,
                process: None,
            }),
            kind: EventKind::ListenerOpened {
                port,
                endpoint: Some(harw_dod_signals::ListenerEndpoint {
                    protocol: harw_dod_signals::ListenerTransport::Tcp,
                    address: address.parse().map_err(ctx("test address"))?,
                    socket_uid: uid,
                    owner: harw_dod_signals::ListenerOwner::Resolved,
                }),
            },
            ..listener_event(port)
        })
    }

    /// Zusammenfassung und Herkunft je Befund über `events`, ausgewertet mit
    /// einer vorbereiteten, leeren Historie.
    fn listener_provenance(
        events: &[SecurityEvent],
        kids: &CgroupKids,
    ) -> TestResult<Vec<(String, Provenance)>> {
        let mut history = ListenerHistory::new();
        history.observe(&[], Timestamp::UNIX_EPOCH);
        let scope = NetworkScope::empty();
        let inputs = RuleInputs {
            listener_history: Some(&history),
            ..RuleInputs::scope_only(&scope)
        };
        let findings = run_rules_checked(&inputs.context(Timestamp::UNIX_EPOCH, &[], events));
        let provenance =
            attribute_provenance(&findings, events, Timestamp::UNIX_EPOCH, inputs, kids);
        assert_eq!(findings.len(), provenance.len());
        Ok(findings
            .iter()
            .map(|finding| finding.summary().to_owned())
            .zip(provenance)
            .collect())
    }

    /// Ein Dienst auf IPv4 und IPv6 ist ein Befund aus zwei Ereignissen; er
    /// behält Benutzer, Auslöser und Sensorherkunft im Export.
    #[test]
    fn test_ipv4_and_ipv6_listener_is_one_finding_with_its_origin() -> TestResult {
        let events = vec![
            bound_listener(8080, "0.0.0.0", 1000)?,
            bound_listener(8080, "::", 1000)?,
        ];
        let found = listener_provenance(&events, &CgroupKids::default())?;
        assert_eq!(found.len(), 1);
        let (_, provenance) = found.first().ok_or(TestError::Missing("provenance"))?;
        assert_eq!(provenance.triggers, vec![0, 1]);
        assert!(provenance.complete);
        assert_eq!(provenance.origin.uid, Some(1000));
        assert!(!provenance.origin.several_sources);

        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let mut rules = listener_cycle();
        let mut buffer = EvidenceBuffer::new(16, 16);
        assert_eq!(
            rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                at(0)?,
                &CgroupKids::default(),
                Some(&mut exporter),
            ),
            0,
            "the learning cycle"
        );
        for event in events {
            buffer.push_event(event);
        }
        assert_eq!(
            rules.evaluate(
                &buffer,
                &harw_observe::NullSink,
                at(5)?,
                &CgroupKids::default(),
                Some(&mut exporter),
            ),
            1
        );
        let line = only_line(&path)?;
        assert_eq!(line["rule_id"], "listener-new");
        assert_eq!(line["dispatch"]["sensor"], "listener-0");
        assert_eq!(line["dispatch"]["uid"], 1000);
        assert_eq!(
            line["origin"],
            serde_json::json!({
                "sensor": "listener-0",
                "listener": {
                    "protocol": "tcp",
                    "address": "::",
                    "port": 8080,
                    "socket_uid": 1000,
                    "owner": "resolved"
                }
            }),
            "one service on every address is one source"
        );
        Ok(())
    }

    /// Hat der volle Lauf mehr Befunde einer Signatur, als Einzelereignisse
    /// sie erklären, stammt mindestens einer anderswoher.
    #[test]
    fn origin_facts_need_a_matching_event_for_every_finding() -> TestResult {
        let events = [drift_in(None, "same"), drift_in(None, "same")];
        let findings = checked_findings(&events)?;
        let facts_over = |events: &[SecurityEvent],
                          findings: &[harw_dod_rules::Finding<harw_dod_rules::RuleChecked>]|
         -> Vec<bool> {
            attribute_provenance(
                findings,
                events,
                Timestamp::UNIX_EPOCH,
                RuleInputs::scope_only(&NetworkScope::empty()),
                &CgroupKids::default(),
            )
            .into_iter()
            .map(|provenance| provenance.facts.is_some())
            .collect()
        };
        assert_eq!(facts_over(&events, &findings), [true, true]);
        assert_eq!(facts_over(&events[..1], &findings), [false, false]);
        assert_eq!(facts_over(&events, &findings[..1]), [true]);
        assert_eq!(facts_over(&[], &findings), [false, false]);
        Ok(())
    }

    /// Adresse und Programm eines Listeners stehen in der Exportzeile, aber
    /// auf keiner Stufe im Journal.
    #[test]
    fn origin_values_reach_the_export_but_no_log_level() -> TestResult {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();
        let dir = tempfile::tempdir().map_err(ctx("tempdir"))?;
        let path = dir.path().join("findings.jsonl");
        let host = harw_types::HostId::try_from_str("host-a").map_err(ctx("host id"))?;
        let mut exporter = FindingsExporter::new(path.clone(), host);
        let mut event = bound_listener(8080, "198.51.100.77", 1000)?;
        if let Some(actor) = event.actor.as_mut() {
            actor.process = Some(harw_dod_signals::ProcessContext {
                pid: 4_711,
                ppid: None,
                comm: Some("zebra-daemon".to_owned()),
                euid: None,
                start_boottime_ns: None,
            });
        }
        let (learned, now) = (at(0)?, at(5)?);
        let mut rules = listener_cycle();
        let mut buffer = EvidenceBuffer::new(16, 16);
        let reported = tracing::subscriber::with_default(subscriber, || {
            let kids = CgroupKids::default();
            let sink = harw_observe::NullSink;
            rules.evaluate(&buffer, &sink, learned, &kids, Some(&mut exporter));
            buffer.push_event(event);
            rules.evaluate(&buffer, &sink, now, &kids, Some(&mut exporter))
        });
        assert_eq!(reported, 1);

        let line = only_line(&path)?;
        assert_eq!(line["origin"]["listener"]["address"], "198.51.100.77");
        assert_eq!(line["origin"]["process"]["name"], "zebra-daemon");
        let text = captured.text()?;
        assert!(text.contains("security rule finding detail"), "{text}");
        for leaked in ["198.51.100.77", "zebra-daemon"] {
            assert!(!text.contains(leaked), "{leaked} reached the log: {text}");
        }
        Ok(())
    }

    /// Derselbe Port und Benutzer aus zwei Cgroups: der Benutzer steht fest,
    /// die Cgroup nicht.
    #[test]
    fn test_one_listener_from_two_cgroups_keeps_only_the_shared_uid() -> TestResult {
        let mut kids = CgroupKids::default();
        let mut events = Vec::new();
        for (path, kid, address) in [
            ("/sys/fs/cgroup/a.scope", 41, "0.0.0.0"),
            ("/sys/fs/cgroup/b.scope", 42, "::"),
        ] {
            kids.record(path, kid);
            let mut event = bound_listener(8080, address, 1000)?;
            if let Some(actor) = event.actor.as_mut() {
                actor.cgroup = Some(harw_types::CgroupId::from_str(path));
            }
            events.push(event);
        }
        let found = listener_provenance(&events, &kids)?;
        assert_eq!(found.len(), 1);
        let (_, provenance) = found.first().ok_or(TestError::Missing("provenance"))?;
        assert_eq!(provenance.origin.uid, Some(1000));
        assert_eq!(provenance.origin.cgroup_kid, None);
        assert!(provenance.origin.several_sources);
        Ok(())
    }

    #[test]
    fn test_two_different_listeners_keep_their_own_origin() -> TestResult {
        let events = [
            bound_listener(8080, "0.0.0.0", 1000)?,
            bound_listener(8080, "127.0.0.1", 1001)?,
        ];
        let found = listener_provenance(&events, &CgroupKids::default())?;
        let origins: Vec<(Option<u32>, Vec<usize>, bool)> = found
            .into_iter()
            .map(|(_, provenance)| {
                (
                    provenance.origin.uid,
                    provenance.triggers,
                    provenance.origin.several_sources,
                )
            })
            .collect();
        assert_eq!(
            origins,
            vec![
                (Some(1000), vec![0], false),
                (Some(1001), vec![1], false)
            ]
        );
        Ok(())
    }

    /// Der Sammelbefund behält, was seine Mitglieder gemeinsam haben. Die
    /// ersten 32 Listener gehören nicht zu ihm, auch nicht ihre
    /// Wiederholungen; über [`MAX_TRIGGER_EVENTS`] ist er nicht vollständig.
    #[test]
    fn test_collective_listener_finding_keeps_the_shared_origin() -> TestResult {
        let individual = ListenerNewRule::MAX_FINDINGS_PER_OWNER;
        let burst = |extra: usize| -> TestResult<Vec<SecurityEvent>> {
            let mut events = Vec::new();
            for port in (2_000_u16..).take(individual.saturating_add(extra)) {
                events.push(bound_listener(port, "0.0.0.0", 1000)?);
            }
            events.push(bound_listener(2_000, "::", 1000)?);
            Ok(events)
        };
        let collective = |events: &[SecurityEvent]| -> TestResult<Provenance> {
            let summary = ListenerNewRule::collective_summary(ListenerOwner::Uid(1000));
            listener_provenance(events, &CgroupKids::default())?
                .into_iter()
                .find(|(text, _)| *text == summary)
                .map(|(_, provenance)| provenance)
                .ok_or(TestError::Missing("collective finding"))
        };
        let subject = CoarseSubject::of_summary(&ListenerNewRule::collective_summary(
            ListenerOwner::Uid(1000),
        ));

        // Ein einziger überzähliger Port auf IPv4 und IPv6 ist eine Quelle.
        let mut events = burst(1)?;
        events.push(bound_listener(2_032, "::", 1000)?);
        let one = collective(&events)?;
        assert_eq!(one.triggers, vec![32, 34]);
        assert!(one.complete);
        assert_eq!(
            one.origin,
            FindingOrigin {
                uid: Some(1000),
                cgroup_kid: None,
                subject: subject.clone(),
                several_sources: false,
            }
        );

        let several = collective(&burst(3)?)?;
        assert_eq!(several.triggers, vec![32, 33, 34]);
        assert!(several.complete);
        assert_eq!(several.origin.uid, Some(1000));
        assert_eq!(several.origin.subject, subject);
        assert!(several.origin.several_sources);

        let truncated = collective(&burst(MAX_TRIGGER_EVENTS + 1)?)?;
        assert_eq!(truncated.triggers.len(), MAX_TRIGGER_EVENTS);
        assert!(!truncated.complete);
        assert_eq!(truncated.origin.uid, Some(1000));
        Ok(())
    }

    /// PL-100 WP1.6: auf `warn` steht je Befund nur Regel, Schwere und
    /// Zähler — weder ein Kontoname aus einem Home-Pfad noch Kennungen.
    #[test]
    fn test_warn_level_carries_only_rule_severity_and_counts() -> TestResult {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let evidence = SecurityEvidence::capture(
            vec![],
            vec![SecurityEvent {
                sensor: SensorId::from_str("probe-fs-0"),
                observed_at: Timestamp::UNIX_EPOCH,
                actor: None,
                kind: EventKind::FileWrite {
                    path: "/home/alice-example/.bashrc".to_owned(),
                },
            }],
            Timestamp::UNIX_EPOCH,
        )
        .map_err(ctx("well-formed content always encodes"))?;

        let reported = tracing::subscriber::with_default(subscriber, || {
            report_findings(
                &harw_observe::NullSink,
                &evidence,
                &[],
                Timestamp::UNIX_EPOCH,
                RuleInputs::scope_only(&NetworkScope::empty()),
                &CgroupKids::default(),
                None,
                ReportOutputs::default(),
            )
        });

        assert_eq!(reported, 1);
        let text = captured.text()?;
        assert!(text.contains("security rule finding"), "{text}");
        assert!(text.contains("persistence-write"), "{text}");
        assert!(text.contains("occurrences=1"), "{text}");
        for leaked in [
            "alice-example",
            ".bashrc",
            "finding_id",
            "dedup_key",
            "first_seen",
            "hardness",
            "summary",
        ] {
            assert!(!text.contains(leaked), "{leaked} reached warn: {text}");
        }
        Ok(())
    }

    /// Je Regel und Schwere eine Zeile, danach höchstens stündlich die
    /// Anzahl — auch wenn nach der Stunde kein Befund mehr dazukommt.
    #[test]
    fn test_finding_log_writes_one_line_then_hourly_counts() -> TestResult {
        use crate::log_gate::REPEAT_INTERVAL;

        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .finish();
        let start = Instant::now();
        let mut log = FindingLog::default();

        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..1_000 {
                log.note("egress-flow", Severity::High, 1, start);
            }
            log.note("egress-flow", Severity::Low, 1, start);
            log.flush(start);
            log.flush(start + REPEAT_INTERVAL);
            log.flush(start + REPEAT_INTERVAL);
        });

        let text = captured.text()?;
        assert_eq!(text.lines().count(), 3, "{text}");
        assert_eq!(text.matches("occurrences=1").count(), 2, "{text}");
        assert!(text.contains("reported=999"), "{text}");
        Ok(())
    }
}
