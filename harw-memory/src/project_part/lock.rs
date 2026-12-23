//! Exklusive Dateisperre mit begrenzter Wartezeit.

use std::fs::{File, TryLockError};
use std::io;
use std::thread;
use std::time::{Duration, Instant};

/// Höchste Wartezeit auf eine belegte Sperre.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause zwischen zwei Versuchen.
const LOCK_RETRY: Duration = Duration::from_millis(10);

/// Sperrt `file` exklusiv. Das Schließen der Datei gibt die Sperre frei.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`], wenn die Sperre fünf Sekunden belegt bleibt;
/// sonst der Fehler des Betriebssystems.
pub(crate) fn lock_exclusive(file: &File) -> io::Result<()> {
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        thread::sleep(LOCK_RETRY);
    }
}
