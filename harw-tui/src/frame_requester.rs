//! Frame-Anforderungskanal für `harw-tui`.
//!
//! Verantwortungsbereich: Bereitstellung eines leichtgewichtigen Mechanismus,
//! mit dem beliebige Programmteile das Neuzeichnen eines TUI-Frames anfordern
//! können — entweder sofort oder nach einem konfigurierbaren Delay.
//!
//! Exportierte Typen: [`FrameRequester`], [`frame_channel`], [`MIN_FRAME_INTERVAL`].
//!
//! Nebenläufigkeitsmodell: `FrameRequester` ist `Clone` und `Send + Sync` (via
//! `tokio::sync::mpsc::Sender`). Ein Slot repräsentiert ein ungelesenes
//! Redraw-Signal. Wiederholte Anfragen koaleszieren direkt am Produzenten.
//!
//! Fehlertypen: keine — gesendete Frames werden mit `let _ = …` stille verworfen,
//! falls der Receiver bereits geschlossen wurde.
//!
//! Spec-Quelle: `docs/design/tui-architecture.md`,
//! Abschnitt 2.5 + SLICE 4.
//!
//! # Beispiele
//!
//! ```ignore
//! use harw_tui::frame_requester::{frame_channel, MIN_FRAME_INTERVAL};
//!
//! let (requester, mut rx) = frame_channel();
//! requester.schedule_frame();
//! assert!(rx.try_recv().is_ok());
//! ```

use std::time::Duration;

// ---------------------------------------------------------------------------
// Konstante
// ---------------------------------------------------------------------------

/// Mindestabstand zwischen zwei Draw-Frames (~60 FPS).
///
/// Ein späterer Scheduler-Task liest Anfragen vom `Receiver` und
/// koalesziert sie: Er wartet mindestens `MIN_FRAME_INTERVAL` zwischen zwei
/// aufeinanderfolgenden `TuiEvent::Draw`-Sendungen, damit die CPU nicht durch
/// unnötige Redraws belastet wird.
///
/// Spec-Quelle: Abschnitt 2.5 der Redesign-Spec.
pub(crate) const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);

// ---------------------------------------------------------------------------
// Typen
// ---------------------------------------------------------------------------

/// Leichtgewichtiger Handle zum Anfordern eines TUI-Frame-Redraws.
///
/// # Beschreibung
/// Hält einen `Sender<()>` auf den Frame-Kanal. Jeder Klon des
/// `FrameRequester` teilt denselben Kanal; es spielt keine Rolle, welcher
/// Klon `schedule_frame` aufruft.
///
/// # Nebenläufigkeit
/// `Clone + Send + Sync`. Kann sicher aus mehreren Threads/Tasks gleichzeitig
/// verwendet werden, da `Sender` thread-safe ist.
///
/// Spec-Quelle: Abschnitt 2.5 + SLICE 4 der Redesign-Spec.
#[derive(Clone)]
pub(crate) struct FrameRequester {
    tx: tokio::sync::mpsc::Sender<()>,
}

impl FrameRequester {
    /// Fordert sofort einen Frame-Redraw an.
    ///
    /// # Beschreibung
    /// Ein voller Slot ist bereits eine ausstehende Zeichenanforderung;
    /// ein weiteres Signal ist redundant. Ein geschlossener Kanal beendet
    /// nur die Darstellung, nicht den fachlichen Event-Transport.
    ///
    /// # Nebenläufigkeit
    /// Sicher aus beliebigen Threads/Tasks aufrufbar.
    ///
    /// Spec-Quelle: Abschnitt 2.5 der Redesign-Spec.
    pub(crate) fn schedule_frame(&self) {
        let _ = self.tx.try_send(());
    }
}

/// Local, allocation-free gate for hot model preview events. The reducer still
/// applies every delta in order; only redundant intermediate paints are skipped.
#[derive(Default)]
pub(crate) struct PreviewFrameGate {
    last: Option<std::time::Instant>,
}

impl PreviewFrameGate {
    pub(crate) fn allow(&mut self, now: std::time::Instant) -> bool {
        if self.last.is_some_and(|last| now.saturating_duration_since(last) < MIN_FRAME_INTERVAL) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

// ---------------------------------------------------------------------------
// Kanal-Konstruktor
// ---------------------------------------------------------------------------

/// Erzeugt einen neuen Frame-Kanal und gibt `(FrameRequester, Receiver)` zurück.
///
/// # Beschreibung
/// Legt einen MPSC-Kanal mit einem Slot an. Der zurückgegebene `FrameRequester`
/// darf geklont und an beliebige Widgets / Tasks verteilt werden. Der
/// `Receiver<()>` verbleibt beim Event-Loop-Task (Scheduler), der
/// Draw-Signale auf `MIN_FRAME_INTERVAL` koalesziert und dann
/// `TuiEvent::Draw` weiterleitet.
///
/// # Rückgabe
/// `(FrameRequester, tokio::sync::mpsc::Receiver<()>)` — Sender-Handle
/// und zugehöriger Empfänger.
///
/// Spec-Quelle: Abschnitt 2.5 + SLICE 4 der Redesign-Spec.
pub(crate) fn frame_channel() -> (FrameRequester, tokio::sync::mpsc::Receiver<()>) {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    (FrameRequester { tx }, rx)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    /// Prüft, dass `schedule_frame` ein Signal sofort über `try_recv` lesbar macht.
    #[test]
    fn test_schedule_frame_liefert_signal() -> TestResult {
        // Tokio-Runtime wird für `frame_channel` (channel(1)) nicht
        // benötigt — nur für `tokio::spawn`. Der Kanal selbst ist sync-nutzbar.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(ctx("Runtime"))?;
        let _guard = rt.enter();

        let (requester, mut rx) = frame_channel();
        requester.schedule_frame();

        assert_eq!(
            rx.try_recv(),
            Ok(()),
            "schedule_frame() muss sofort ein () auf den Kanal senden"
        );
        Ok(())
    }

    #[test]
    fn burst_is_bounded_and_can_wake_again() -> TestResult {
        let (requester, mut rx) = frame_channel();
        for _ in 0..10_000 {
            requester.schedule_frame();
        }
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err());
        requester.schedule_frame();
        assert_eq!(rx.try_recv(), Ok(()));
        Ok(())
    }

    #[test]
    fn preview_frames_are_rate_limited_without_delaying_first_frame() {
        let first = std::time::Instant::now();
        let mut gate = PreviewFrameGate::default();
        assert!(gate.allow(first));
        assert!(!gate.allow(first + Duration::from_millis(1)));
        assert!(gate.allow(first + MIN_FRAME_INTERVAL));
    }

    /// Prüft, dass ohne Aufruf kein Signal im Kanal liegt.
    #[test]
    fn test_kein_signal_ohne_schedule() -> TestResult {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(ctx("Runtime"))?;
        let _guard = rt.enter();

        let (_requester, mut rx) = frame_channel();

        assert!(
            rx.try_recv().is_err(),
            "Ohne schedule_frame() darf kein Signal im Kanal sein"
        );
        Ok(())
    }

    /// Prüft, dass mehrere Klone desselben Requesters auf denselben Kanal senden.
    #[test]
    fn test_klone_teilen_kanal() -> TestResult {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(ctx("Runtime"))?;
        let _guard = rt.enter();

        let (requester, mut rx) = frame_channel();
        let requester2 = requester.clone();

        requester.schedule_frame();
        requester2.schedule_frame();

        assert_eq!(rx.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err(), "Ein Frame genügt für beide Klone");
        requester2.schedule_frame();
        assert_eq!(rx.try_recv(), Ok(()), "Nach dem Lesen kann erneut geweckt werden");
        Ok(())
    }
}
