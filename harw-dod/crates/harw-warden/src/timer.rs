//! Der Hold-Timer-Thread: [`spawn_hold_sweeper`] (PL-100 WP 3.1,
//! Entscheidung O3).
//!
//! # Zweck
//! Ein Freeze mit signierter Haltedauer wird bei Ablauf aufgetaut — und nur
//! aufgetaut. Die Logik liegt vollständig in
//! [`harw_dod_warden::Warden::expire_holds`] (ruft ausschließlich den
//! `CgroupThawer`, nie den Isolator oder Killer, und prüft das Ziel vor dem
//! Auftauen erneut). Dieses Modul liefert nur den Takt: ein eigener Thread,
//! der sofort nach dem Start (überfällige Holds aus der Ausfallzeit) und
//! danach alle [`HOLD_SWEEP_INTERVAL`] einen Durchlauf startet und die Uhr
//! liest. Ein blockierter Timer (Sperre oder Hold-Speicher) wird beim ersten
//! Mal geloggt, danach höchstens stündlich mit der Anzahl blockierter
//! Durchläufe und einmal beim Ende ([`crate::log_gate`]), auch wenn der
//! Zustand jede Sekunde wechselt. Derselbe Durchlauf räumt
//! höchstens alle `harw_dod_warden::warden::CONTAINMENT_SWEEP_SECS`
//! Eindämmungsmarker verschwundener cgroups und liegengebliebene Marker
//! freigegebener Eindämmungen ab (`HoldSweep::cleared`, Owner-Review
//! 4505015305).
//!
//! # Nebenläufigkeit
//! Der Thread teilt den `Arc<Warden>` mit den Verbindungs-Threads; der
//! Warden serialisiert Eingriffe und Holds über seine Sperre. Der Thread
//! wird nach `restrict_self()` und nach dem seccomp-Filter gestartet und
//! erbt beide (`crate::seccomp` erlaubt dafür `clone3`/`clone`,
//! `prctl(PR_SET_NAME)` für den Thread-Namen und
//! `clock_nanosleep`/`nanosleep`).
//!
//! # Fehler
//! [`WardenBinError::HoldTimerSpawn`], wenn der Thread nicht startet.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_dod_warden::{HoldSweep, Warden};

use crate::error::WardenBinError;
use crate::log_gate::{LogGate, LogStep};

/// Abstand zwischen zwei Durchläufen des Hold-Timers.
pub const HOLD_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Starts the hold timer thread (first sweep immediately).
///
/// # Arguments
/// - `warden` (`Arc<Warden>`): der produktive Warden.
///
/// # Errors
/// - [`WardenBinError::HoldTimerSpawn`]: der Thread ließ sich nicht starten.
pub fn spawn_hold_sweeper(warden: Arc<Warden>) -> Result<(), WardenBinError> {
    std::thread::Builder::new()
        .name("hold-timer".to_owned())
        .spawn(move || sweep_forever(&warden))
        .map_err(WardenBinError::HoldTimerSpawn)?;
    Ok(())
}

// Endlosschleife des Hold-Timers: Durchlauf, dann warten. Das Gate für die
// Meldung „blockiert" lebt so lange wie die Schleife.
fn sweep_forever(warden: &Warden) {
    let mut blocked_log = LogGate::new();
    loop {
        log_sweep(
            warden.expire_holds(jiff::Timestamp::now()),
            &mut blocked_log,
            Instant::now(),
        );
        std::thread::sleep(HOLD_SWEEP_INTERVAL);
    }
}

// Meldet einen Durchlauf, wenn er etwas getan hat. Ein blockierter Timer
// ergibt eine `error`-Zeile, danach höchstens stündlich eine mit
// `occurrences` und beim Ende eine `info`-Zeile; dazwischen `debug`. Gibt
// zurück, ob dieser Durchlauf blockiert war.
fn log_sweep(sweep: HoldSweep, blocked_log: &mut LogGate, now: Instant) -> bool {
    if sweep.blocked {
        let step = blocked_log.hit(now);
        if step == LogStep::Quiet {
            tracing::debug!("hold timer sweep still incomplete");
        } else {
            tracing::error!(
                occurrences = step.occurrences(),
                "hold timer sweep incomplete (enforcement lock or hold recovery unavailable)"
            );
        }
    } else if let Some(unlogged) = blocked_log.recovered() {
        tracing::info!(unlogged, "hold timer sweep is no longer blocked");
    }
    if sweep.abandoned > 0 {
        tracing::error!(
            abandoned = sweep.abandoned,
            "hold timer gave up thawing; the cgroups stay frozen until a signed thaw"
        );
    }
    if sweep.thawed > 0 || sweep.dropped > 0 || sweep.retried > 0 || sweep.cleared > 0 {
        tracing::info!(
            thawed = sweep.thawed,
            dropped = sweep.dropped,
            retried = sweep.retried,
            cleared_containments = sweep.cleared,
            "hold timer sweep finished"
        );
    }
    sweep.blocked
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{HOLD_SWEEP_INTERVAL, log_sweep};
    use crate::log_gate::{LogGate, LogStep};
    use harw_dod_warden::HoldSweep;

    #[test]
    fn test_sweep_interval_is_short_enough_for_second_granular_holds() {
        assert!(HOLD_SWEEP_INTERVAL <= std::time::Duration::from_secs(1));
    }

    #[test]
    fn test_log_sweep_accepts_every_shape_and_tracks_the_blocked_state() {
        let now = Instant::now();
        let mut log = LogGate::new();
        assert!(!log_sweep(HoldSweep::default(), &mut log, now));
        let busy = HoldSweep {
            thawed: 1,
            dropped: 1,
            retried: 1,
            abandoned: 1,
            cleared: 1,
            blocked: true,
        };
        assert!(log_sweep(busy, &mut log, now));
        // Weiter blockiert: nur gezählt, Zustand bleibt.
        assert!(log_sweep(busy, &mut log, now));
        // Wieder frei.
        assert!(!log_sweep(HoldSweep::default(), &mut log, now));
        assert_eq!(log.recovered(), None, "the recovery line was written");
        // Nur abgeräumte Eindämmungen: kein blockierter Zustand.
        let cleared = HoldSweep {
            cleared: 2,
            ..HoldSweep::default()
        };
        assert!(!log_sweep(cleared, &mut log, now));
    }

    #[test]
    fn test_flapping_block_stays_quiet_within_the_interval() {
        let now = Instant::now();
        let mut log = LogGate::new();
        let blocked = HoldSweep {
            blocked: true,
            ..HoldSweep::default()
        };
        for _ in 0..1000 {
            assert!(log_sweep(blocked, &mut log, now));
            assert!(!log_sweep(HoldSweep::default(), &mut log, now));
        }
        assert_eq!(log.hit(now), LogStep::Quiet);
    }
}
