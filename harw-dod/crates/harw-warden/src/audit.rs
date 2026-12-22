//! Der echte Audit-Sink dieses Binaries: [`TracingAuditSink`].
//!
//! # Warum diese Crate ihn liefern muss
//! `harw-dod-warden` liefert bewusst nur `RecordingAuditSink` — laut dessen
//! eigener Moduldoku: „Bestimmt für Tests — kein echtes Audit-Ziel. Ein
//! echtes Ziel ist Sache des künftigen Binaries (AW5-04b)." Dieses Binary
//! ist genau das; [`TracingAuditSink`] ist die versprochene Umsetzung.
//!
//! # Warum `tracing`, keine zusätzliche Abhängigkeit
//! `tracing` ist ohnehin durch `--log` Pflicht (siehe `crate`-Moduldoku).
//! Ein Audit-Eintrag über `tracing::info!`/`warn!`/`error!` erreicht
//! denselben Betreiber-Kanal (z. B. `journalctl -f`), den jedes andere
//! Binary dieses Programms bereits nutzt — kein zusätzliches Blatt-Crate
//! (Datei-Sink, Netzwerk-Sink) nur für dieses eine Ziel, und ausdrücklich
//! **kein** Netz (siehe `crate`-Moduldoku, Abschnitt „Kein Netz").
//!
//! # Warum dieser Sink Inhalt tragen darf
//! Siehe `harw_dod_warden::audit`-Moduldoku, Abschnitt „Warum `AuditEvent`
//! Inhalt tragen darf, `WardenResponse` aber nicht": das Audit-Protokoll
//! verlässt den Vertrauensbereich des Warden nicht (im Unterschied zu
//! [`harw_dod_warden_proto::WardenResponse`] über den Socket, siehe
//! `crate::ipc`). Diese Implementierung protokolliert deshalb jedes Feld
//! strukturiert, statt es wie eine Wire-Antwort zu behandeln — mit einer
//! Grenze (PL-100 Journal-Hygiene): Ereignisse auf `warn` und `error`
//! nennen wie die auf `info` nur Aktionsart und festen Grund; der
//! cgroup-Pfad steht nur in einem eigenen `debug`-Ereignis. Das dauerhafte,
//! vollständige Protokoll ist das hash-verkettete Aktions-Ledger im
//! StateDirectory.
//!
//! # Wiederholungen füllen das Journal nicht
//! Eine Ablehnung oder Störung kann ein Peer beliebig oft auslösen. Je
//! Ereignis, Aktionsart und festem Grund erscheint deshalb die erste Zeile
//! und danach höchstens stündlich eine Zeile mit der Anzahl
//! ([`crate::log_gate`]); dazwischen steht jedes Ereignis auf `debug`.
//!
//! # Ungeprüfte Pfade nur escapet
//! Eine Ablehnung kann vor der Nachprüfung entstehen; ihr cgroup-Pfad ist
//! dann vom Peer frei gewählt (`CgroupId` garantiert nur „nicht leer“) und
//! darf Steuerzeichen oder Zeilenumbrüche enthalten. Die `debug`-Ereignisse
//! zu [`AuditEvent::Denied`], [`AuditEvent::Unavailable`],
//! [`AuditEvent::ExecutionFailed`] und den Hold-Ereignissen loggen den Pfad
//! deshalb mit `Debug` (`?`), das Steuerzeichen escapet; dasselbe gilt für
//! jeden anderen Pfad in diesem Modul.
//!
//! # Nebenläufigkeit
//! [`TracingAuditSink`] zählt Ledger-Schreibfehler pro Prozess. `record` schreibt
//! ausschließlich an `tracing`, das selbst für Nebenläufigkeit sorgt. Sicher
//! aus mehreren Threads gleichzeitig aufrufbar (jeder von
//! [`crate::ipc::serve_forever`] gestartete Verbindungs-Thread ruft
//! potenziell gleichzeitig auf).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use harw_dod_warden::{AuditEvent, AuditLedgerPhase, AuditSink};

use crate::log_gate::{LogGate, LogStep};

const AUDIT_SOURCE: &str = "harw::dod::warden_audit";

// Ereignis, Aktionsart und fester Grund (oder Phase) einer Zeile. Alle drei
// stammen aus festen Mengen, nie vom Peer: die Karte bleibt klein.
type GateKey = (&'static str, &'static str, String);

/// Schreibt jeden Audit-Eintrag als strukturiertes `tracing`-Ereignis.
///
/// # Description
/// Emits process-local ledger failure evidence through the operator journal.
/// Repeated failures and refusals are counted between two lines (see module
/// docs).
#[derive(Debug, Default)]
pub struct TracingAuditSink {
    ledger_failures: Mutex<u64>,
    gates: Mutex<BTreeMap<GateKey, LogGate>>,
}

impl TracingAuditSink {
    /// Baut einen neuen Sink.
    ///
    /// # Returns
    /// Einen [`TracingAuditSink`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    // Zählt ein Ereignis und sagt, ob seine Zeile fällig ist.
    fn step(&self, event: &'static str, kind: &'static str, reason: impl Into<String>) -> LogStep {
        self.gates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((event, kind, reason.into()))
            .or_default()
            .hit(Instant::now())
    }
}

impl AuditSink for TracingAuditSink {
    /// Schreibt `event` als ein `tracing`-Ereignis passender Stufe.
    ///
    /// # Description
    /// Stufenwahl: [`AuditEvent::Attempting`]/[`AuditEvent::Executed`]/
    /// [`AuditEvent::HoldArmed`] als `info` (Regelbetrieb; der Pfad auf
    /// `debug`),
    /// [`AuditEvent::ContainmentCleared`]/[`AuditEvent::ContainmentRestored`]
    /// als `info` (Kernel-ID und fester Grund; der Pfad auf `debug`),
    /// [`AuditEvent::Denied`]/[`AuditEvent::HoldDropped`]/
    /// [`AuditEvent::ContainmentDegraded`]/[`AuditEvent::ContainmentCompleted`]/
    /// [`AuditEvent::ContainmentUnresolved`] als `warn`,
    /// [`AuditEvent::ExecutionFailed`]/[`AuditEvent::Unavailable`]/
    /// [`AuditEvent::HoldAbandoned`] als `error`. Ab `info` stehen nur die Aktionsart und feste
    /// Gründe — der cgroup-Pfad folgt in einem eigenen `debug`-Ereignis
    /// (keine Pfade ab `info`), dort mit `Debug` escapet (siehe Moduldoku).
    ///
    /// [`AuditEvent::ActionLedgerWriteFailed`], [`AuditEvent::Denied`],
    /// [`AuditEvent::Unavailable`] und [`AuditEvent::ContainmentDegraded`]
    /// sind je Aktionsart und Grund begrenzt: die erste Zeile, dann höchstens
    /// stündlich eine mit `occurrences`, dazwischen `debug`.
    ///
    /// # Arguments
    /// - `event` (`AuditEvent`): der aufzuzeichnende Eintrag.
    fn record(&self, event: AuditEvent) {
        match event {
            AuditEvent::ActionLedgerWriteFailed { action, phase } => {
                let mut total = self
                    .ledger_failures
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *total = total.saturating_add(1);
                let (phase, effect) = match phase {
                    AuditLedgerPhase::Attempt => ("attempt", "action_blocked"),
                    AuditLedgerPhase::Outcome => ("outcome", "outcome_not_recorded"),
                };
                let step = self.step("ledger-write-failed", action.kind_name(), phase);
                if step == LogStep::Quiet {
                    tracing::debug!(
                        warden_action_ledger_append_failures_total = *total,
                        phase,
                        effect,
                        kind = action.kind_name(),
                        "warden action ledger append still failing"
                    );
                } else {
                    tracing::error!(
                        target: AUDIT_SOURCE,
                        source = %AUDIT_SOURCE,
                        warden_action_ledger_append_failures_total = *total,
                        phase,
                        effect,
                        kind = action.kind_name(),
                        occurrences = step.occurrences(),
                        "warden action ledger append failed"
                    );
                }
            }
            AuditEvent::Attempting { action } => {
                tracing::info!(kind = action.kind_name(), "warden attempting action");
                tracing::debug!(cgroup = ?action.cgroup(), "attempted action target");
            }
            AuditEvent::Executed { audit } => {
                tracing::info!(audit_name = %audit.audit_name, "warden executed action");
                tracing::debug!(cgroup = ?audit.action.cgroup(), "executed action target");
            }
            AuditEvent::ExecutionFailed { action } => {
                tracing::error!(kind = action.kind_name(), "warden action execution failed");
                tracing::debug!(cgroup = ?action.cgroup(), "failed action target");
            }
            AuditEvent::Denied { action, reason } => {
                let step = self.step("denied", action.kind_name(), reason.to_string());
                if step == LogStep::Quiet {
                    tracing::debug!(
                        kind = action.kind_name(),
                        reason = %reason,
                        "warden denied action again"
                    );
                } else {
                    tracing::warn!(
                        kind = action.kind_name(),
                        reason = %reason,
                        occurrences = step.occurrences(),
                        "warden denied action"
                    );
                }
                tracing::debug!(cgroup = ?action.cgroup(), "denied action target");
            }
            AuditEvent::Unavailable { action, reason } => {
                let step = self.step("unavailable", action.kind_name(), reason);
                if step == LogStep::Quiet {
                    tracing::debug!(
                        kind = action.kind_name(),
                        reason,
                        "warden still cannot act (fail closed)"
                    );
                } else {
                    tracing::error!(
                        kind = action.kind_name(),
                        reason,
                        occurrences = step.occurrences(),
                        "warden could not act (fail closed)"
                    );
                }
                tracing::debug!(cgroup = ?action.cgroup(), "unavailable action target");
            }
            AuditEvent::HoldArmed { cgroup, thaw_at } => {
                tracing::info!(thaw_at = %thaw_at, "warden hold armed; expiry only thaws");
                tracing::debug!(cgroup = ?cgroup, "armed hold target");
            }
            AuditEvent::HoldDropped { cgroup } => {
                tracing::warn!(
                    "warden dropped a due hold: target changed or not contained by the warden in this boot, nothing thawed"
                );
                tracing::debug!(cgroup = ?cgroup, "dropped hold target");
            }
            AuditEvent::HoldAbandoned { cgroup, attempts } => {
                tracing::error!(
                    attempts,
                    "warden gave up thawing a due hold; the cgroup stays frozen until a signed thaw"
                );
                tracing::debug!(cgroup = ?cgroup, "abandoned hold target");
            }
            AuditEvent::ContainmentDegraded { action, reason } => {
                // Ob die Aktion selbst gelang, sagen `Executed` bzw.
                // `ExecutionFailed`; hier nur der Schritt des Protokolls.
                let step = self.step("containment-degraded", action.kind_name(), reason);
                if step == LogStep::Quiet {
                    tracing::debug!(
                        kind = action.kind_name(),
                        reason,
                        "warden containment marker protocol step still failing"
                    );
                } else {
                    tracing::warn!(
                        kind = action.kind_name(),
                        reason,
                        occurrences = step.occurrences(),
                        "warden containment marker protocol step failed"
                    );
                }
                tracing::debug!(cgroup = ?action.cgroup(), "degraded containment target");
            }
            AuditEvent::ContainmentCleared {
                cgroup,
                kernel_id,
                reason,
            } => {
                tracing::info!(
                    kernel_id = kernel_id.get(),
                    reason,
                    "warden cleared a stale containment marker"
                );
                tracing::debug!(cgroup = ?cgroup, "cleared containment target");
            }
            AuditEvent::ContainmentRestored { cgroup, kernel_id } => {
                tracing::info!(
                    kernel_id = kernel_id.get(),
                    "warden restored the missing containment marker of a cgroup that is still frozen"
                );
                tracing::debug!(cgroup = ?cgroup, "restored containment target");
            }
            AuditEvent::ContainmentCompleted { cgroup, kernel_id } => {
                tracing::warn!(
                    kernel_id = kernel_id.get(),
                    "warden completed an unfinished containment of a frozen cgroup; its freeze bit belongs to another owner and no warden release lifts it"
                );
                tracing::debug!(cgroup = ?cgroup, "completed containment target");
            }
            AuditEvent::ContainmentUnresolved {
                cgroup,
                kernel_id,
                reason,
            } => {
                tracing::warn!(
                    kernel_id = kernel_id.get(),
                    reason,
                    "warden left a containment unresolved; a leftover marker keeps job.resume refused until a signed thaw clears it"
                );
                tracing::debug!(cgroup = ?cgroup, "unresolved containment target");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::TracingAuditSink;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_dod_warden::{AuditEvent, AuditLedgerPhase, AuditSink};
    use harw_dod_warden_proto::{Denial, WardenAction};
    use harw_types::CgroupId;

    fn cgroup(id: &str) -> TestResult<CgroupId> {
        CgroupId::try_from_str(id).map_err(ctx("non-empty id"))
    }

    // Fängt die formatierte `tracing`-Ausgabe für eine Prüfung ein.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("capture poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        fn text(&self) -> TestResult<String> {
            let bytes = self
                .0
                .lock()
                .map_err(|_| TestError::Missing("capture lock"))?
                .clone();
            String::from_utf8(bytes).map_err(ctx("utf-8 log output"))
        }
    }

    #[test]
    fn test_unverified_cgroup_paths_are_escaped_in_debug_lines() -> TestResult {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // Ein vom Peer frei gewählter Pfad mit Zeilenumbruch: er darf keine
        // eigene, gefälschte Journal-Zeile erzeugen.
        let action = WardenAction::FreezeCgroup {
            cgroup: cgroup("harw.slice/evil\nINFO forged entry")?,
        };
        tracing::subscriber::with_default(subscriber, || {
            TracingAuditSink::new().record(AuditEvent::Denied {
                action,
                reason: Denial::ProofMismatch,
            });
        });
        let text = capture.text()?;
        let line = text
            .lines()
            .find(|line| line.contains("denied action target"))
            .ok_or(TestError::Missing("debug line with the target"))?;
        assert!(line.contains("forged entry"), "{text}");
        assert!(
            !text.lines().any(|line| line.starts_with("INFO forged")),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn test_review_d1_ledger_failure_journal_counts_attempts_and_outcomes() -> TestResult {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = crate::journal_formatter(crate::cli::LogLevel::Info)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let action = WardenAction::FreezeCgroup {
            cgroup: cgroup("harw.slice/private-workload")?,
        };
        tracing::subscriber::with_default(subscriber, || {
            let sink = TracingAuditSink::new();
            for phase in [AuditLedgerPhase::Attempt, AuditLedgerPhase::Outcome] {
                sink.record(AuditEvent::ActionLedgerWriteFailed {
                    action: action.clone(),
                    phase,
                });
            }
        });
        let text = capture.text()?;
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        for (line, total, phase, effect) in [
            (lines.first(), 1, "attempt", "action_blocked"),
            (lines.get(1), 2, "outcome", "outcome_not_recorded"),
        ] {
            let line = line.ok_or(TestError::Missing("ledger failure log line"))?;
            assert!(line.contains("source=harw::dod::warden_audit"), "{line}");
            assert!(
                line.contains(&format!(
                    "warden_action_ledger_append_failures_total={total}"
                )),
                "{line}"
            );
            assert!(line.contains(&format!("phase=\"{phase}\"")), "{line}");
            assert!(line.contains(&format!("effect=\"{effect}\"")), "{line}");
            assert!(!line.contains("warden_unaudited_actions"), "{line}");
            assert!(!line.contains("private-workload"), "{line}");
        }
        Ok(())
    }

    /// Eine Flut gleicher Ablehnungen ergibt eine Zeile; ein anderer Grund
    /// bekommt seine eigene.
    #[test]
    fn test_repeated_denials_are_counted_instead_of_logged() -> TestResult {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let action = WardenAction::FreezeCgroup {
            cgroup: cgroup("harw.slice/private-workload")?,
        };
        tracing::subscriber::with_default(subscriber, || {
            let sink = TracingAuditSink::new();
            for _ in 0..1_000 {
                sink.record(AuditEvent::Denied {
                    action: action.clone(),
                    reason: Denial::ProofMismatch,
                });
            }
            sink.record(AuditEvent::Denied {
                action,
                reason: Denial::Malformed,
            });
        });
        let text = capture.text()?;
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(!text.contains("private-workload"), "{text}");
        Ok(())
    }

    #[test]
    fn test_record_does_not_panic_for_every_event_variant() -> TestResult {
        let sink = TracingAuditSink::new();
        let action = WardenAction::FreezeCgroup {
            cgroup: cgroup("cgroup-1")?,
        };
        sink.record(AuditEvent::Attempting {
            action: action.clone(),
        });
        sink.record(AuditEvent::Executed {
            audit: harw_dod_warden_proto::WardenActionAudit::for_action(action.clone()),
        });
        sink.record(AuditEvent::ExecutionFailed {
            action: action.clone(),
        });
        sink.record(AuditEvent::ActionLedgerWriteFailed {
            action: action.clone(),
            phase: AuditLedgerPhase::Attempt,
        });
        sink.record(AuditEvent::Denied {
            action: action.clone(),
            reason: Denial::ProofMismatch,
        });
        sink.record(AuditEvent::Unavailable {
            action: action.clone(),
            reason: "action ledger not writable; nothing executed",
        });
        sink.record(AuditEvent::HoldArmed {
            cgroup: action.cgroup().clone(),
            thaw_at: jiff::Timestamp::UNIX_EPOCH,
        });
        sink.record(AuditEvent::HoldDropped {
            cgroup: action.cgroup().clone(),
        });
        sink.record(AuditEvent::HoldAbandoned {
            cgroup: action.cgroup().clone(),
            attempts: 8,
        });
        sink.record(AuditEvent::ContainmentDegraded {
            action: action.clone(),
            reason: "containment index lock not obtained; containing without it",
        });
        sink.record(AuditEvent::ContainmentCleared {
            cgroup: action.cgroup().clone(),
            kernel_id: harw_dod_warden_proto::CgroupKernelId::new(4242).map_err(ctx("kid"))?,
            reason: "hold of a cgroup that no longer exists dropped",
        });
        sink.record(AuditEvent::ContainmentRestored {
            cgroup: action.cgroup().clone(),
            kernel_id: harw_dod_warden_proto::CgroupKernelId::new(4242).map_err(ctx("kid"))?,
        });
        sink.record(AuditEvent::ContainmentCompleted {
            cgroup: action.cgroup().clone(),
            kernel_id: harw_dod_warden_proto::CgroupKernelId::new(4242).map_err(ctx("kid"))?,
        });
        sink.record(AuditEvent::ContainmentUnresolved {
            cgroup: None,
            kernel_id: harw_dod_warden_proto::CgroupKernelId::new(4242).map_err(ctx("kid"))?,
            reason: "marker without a containment record kept (fail closed)",
        });
        Ok(())
    }

    #[test]
    fn test_containment_warnings_name_no_cgroup_path() -> TestResult {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let action = WardenAction::FreezeCgroup {
            cgroup: cgroup("harw.slice/very-identifiable-job")?,
        };
        tracing::subscriber::with_default(subscriber, || {
            TracingAuditSink::new().record(AuditEvent::ContainmentDegraded {
                action,
                reason: "containment marker not created; freezing without it",
            });
        });
        let text = capture.text()?;
        assert!(text.contains("containment marker not created"), "{text}");
        // Neutral: die Meldung behauptet nicht, die Aktion sei weitergelaufen.
        assert!(text.contains("protocol step failed"), "{text}");
        assert!(!text.contains("went on"), "{text}");
        assert!(!text.contains("very-identifiable"), "{text}");
        Ok(())
    }

    // Auch die Meldungen des Abgleichs beim Start nennen ab `info` nur die
    // Kernel-ID und den festen Grund, nie den cgroup-Pfad.
    #[test]
    fn test_reconciliation_events_name_no_cgroup_path() -> TestResult {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let path = cgroup("harw.slice/very-identifiable-job")?;
        let kernel_id = harw_dod_warden_proto::CgroupKernelId::new(4242).map_err(ctx("kid"))?;
        tracing::subscriber::with_default(subscriber, || {
            let sink = TracingAuditSink::new();
            sink.record(AuditEvent::ContainmentUnresolved {
                cgroup: Some(path.clone()),
                kernel_id,
                reason: "cgroup.freeze unreadable; containment kept",
            });
            sink.record(AuditEvent::ContainmentRestored {
                cgroup: path.clone(),
                kernel_id,
            });
            sink.record(AuditEvent::ContainmentCompleted {
                cgroup: path.clone(),
                kernel_id,
            });
            sink.record(AuditEvent::ContainmentCleared {
                cgroup: path,
                kernel_id,
                reason: "startup reconciliation: the cgroup no longer exists or was replaced",
            });
        });
        let text = capture.text()?;
        assert!(text.contains("cgroup.freeze unreadable"), "{text}");
        assert!(text.contains("unfinished containment"), "{text}");
        assert!(text.contains("4242"), "{text}");
        assert!(text.contains("WARN"), "{text}");
        assert!(!text.contains("very-identifiable"), "{text}");
        Ok(())
    }
}
