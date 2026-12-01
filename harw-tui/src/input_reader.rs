//! Terminal-Eingabe-Leser für die harw-tui (Spec-Abschnitt 2.4, SLICE 3).
//!
//! # Verantwortung
//! [`spawn_input_reader`] startet einen dedizierten OS-Thread, der auf
//! Crossterm-Ereignisse wartet und jedes relevante Roh-Ereignis über
//! [`crate::tui_event::from_crossterm`] in ein
//! [`crate::tui_event::TuiEvent`] übersetzt und in einen `tokio::sync::mpsc`-Kanal einspeist. So
//! bleibt der async `tokio::select!`-Loop frei von blockierender I/O.
//!
//! # Schlüsseltypen
//! - [`spawn_input_reader`] — Fabrik, die den Reader-Thread startet.
//!
//! # Fester Not-Aus (2× Ctrl+C)
//! Jedes Ereignis läuft **vor** der Weitergabe durch
//! [`crate::hard_kill::screen_event`]. Ein zweites Ctrl+C innerhalb von
//! [`crate::hard_kill::DOUBLE_PRESS_WINDOW`] löst hier, im Reader-Thread, den
//! Not-Aus aus, sofern ein Turn oder Job läuft — unabhängig davon, welches
//! Fenster offen ist und ob die Async-Schleife gerade antwortet. Die
//! Composition-Root wartet auf [`crate::hard_kill::HardKill::tripped`] und
//! verlässt die Event-Schleife dann selbst; der Reader muss dafür kein
//! eigenes Beenden-Ereignis senden. Siehe [`crate::hard_kill`].
//!
//! # Nebenläufigkeit
//! Der Reader hält den Eingabekanal bis zu seinem Ende. Ein geschlossener
//! Empfänger beendet die Verarbeitung vor dem Fokus-Routing. Der Besitzer
//! stoppt den Thread beim Drop und wartet auf ihn, bevor die TTY freigegeben wird.
//!
//! # Fehler
//! Das Modul erzeugt keine eigenen Fehlertypen. Ein `read()`-Fehler oder ein
//! geschlossener Kanal beendet die Leseschleife still.
//!
//! # Beispiele
//! ```ignore
//! use tokio::sync::mpsc::unbounded_channel;
//! use harw_tui::input_reader::spawn_input_reader;
//!
//! let (tx, mut rx) = unbounded_channel();
//! let handle = spawn_input_reader(tx, hard_kill);
//! // ... im async-Loop: rx.recv().await verarbeiten ...
//! drop(handle); // Der Eingabe-Thread ist beendet.
//! ```

use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};
use tokio::sync::mpsc::UnboundedSender;

use crate::hard_kill::{CtrlCDetector, DOUBLE_PRESS_WINDOW, HardKill, screen_event};
use crate::tui_event::{QueuedTuiEvent, from_crossterm};

const TTY_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Owns the sole TTY reader for the lifetime of the chat loop.
pub(crate) struct InputReader {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Startet den blockierenden Eingabe-Leser-Thread.
///
/// # Beschreibung
/// Spawnt einen OS-Thread, der auf Crossterm-Ereignisse wartet.
/// Jedes gelesene Ereignis wird via [`from_crossterm`] gefiltert:
/// relevante Ereignisse (Key-Press/Repeat, Maus, Paste, Resize) werden als
/// [`crate::tui_event::TuiEvent`] über `tx` gesendet; ignorierte Ereignisse (Key-Release, Fokus)
/// werden verworfen. Die Schleife endet, sobald der Besitzer wegfällt, der Kanal
/// geschlossen ist oder Crossterm einen Fehler liefert.
///
/// # Argumente
/// - `tx`: Sende-Ende des Eingabe-Kanals; Ownership
///   wird an den Thread übergeben.
/// - `hard_kill` (`HardKill`): der Not-Aus, den ein Doppel-Ctrl+C auslöst.
///
/// # Rückgabe
/// Der [`InputReader`] hält den Thread und beendet ihn beim Drop.
///
/// # Nebenläufigkeit
/// Startet genau einen neuen `std::thread`. Eine begrenzte Wartezeit erlaubt
/// das Beenden auch bei einer inaktiven TTY.
///
/// # Beispiele
/// ```ignore
/// use tokio::sync::mpsc::unbounded_channel;
/// use harw_tui::input_reader::spawn_input_reader;
///
/// let (tx, _rx) = unbounded_channel();
/// let _handle = spawn_input_reader(tx, HardKill::live());
/// ```
pub(crate) fn spawn_input_reader(
    tx: UnboundedSender<QueuedTuiEvent>,
    hard_kill: HardKill,
    #[cfg(all(unix, feature = "onion-terminal"))] terminal: Option<
        crate::app::remote_terminal::Capture,
    >,
) -> InputReader {
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let thread = thread::spawn(move || {
        read_input(
            tx,
            hard_kill,
            #[cfg(all(unix, feature = "onion-terminal"))]
            terminal,
            || next_terminal_event(&reader_stop),
        );
    });
    InputReader {
        stop,
        thread: Some(thread),
    }
}

fn next_terminal_event(stop: &AtomicBool) -> io::Result<Option<Event>> {
    while !stop.load(Ordering::Acquire) {
        if event::poll(TTY_POLL_INTERVAL)? && !stop.load(Ordering::Acquire) {
            let event = event::read()?;
            return Ok((!stop.load(Ordering::Acquire)).then_some(event));
        }
    }
    Ok(None)
}

fn read_input(
    tx: UnboundedSender<QueuedTuiEvent>,
    hard_kill: HardKill,
    #[cfg(all(unix, feature = "onion-terminal"))] terminal: Option<
        crate::app::remote_terminal::Capture,
    >,
    mut read: impl FnMut() -> io::Result<Option<Event>>,
) {
    let mut detector = CtrlCDetector::new(DOUBLE_PRESS_WINDOW);
    #[cfg(all(unix, feature = "onion-terminal"))]
    let mut last_chat_generation = None;
    while let Ok(Some(event)) = read() {
        let captured_at = Instant::now();
        if tx.is_closed() {
            break;
        }
        #[cfg(all(unix, feature = "onion-terminal"))]
        let (event, generation) = if let Some(route) = terminal.as_ref() {
            let Some((event, generation)) = route.route(event) else {
                // The focused remote tty owns Ctrl-C and Ctrl-D as bytes.
                detector = CtrlCDetector::new(DOUBLE_PRESS_WINDOW);
                last_chat_generation = None;
                continue;
            };
            if last_chat_generation != Some(generation) {
                detector = CtrlCDetector::new(DOUBLE_PRESS_WINDOW);
                last_chat_generation = Some(generation);
            }
            (event, Some(generation))
        } else {
            (event, None)
        };

        // Zuerst der Not-Aus, dann erst die Weitergabe: er darf nie hinter
        // einer vollen Warteschlange oder einem schluckenden Dialog stehen.
        screen_event(&mut detector, &hard_kill, &event, Instant::now());
        if let Some(tui_event) = from_crossterm(event) {
            let input = QueuedTuiEvent {
                captured_at: Some(captured_at),
                ..QueuedTuiEvent::from(tui_event)
            };
            #[cfg(all(unix, feature = "onion-terminal"))]
            let input = QueuedTuiEvent {
                generation,
                ..input
            };
            // Fehlgeschlagenes Senden bedeutet: Empfänger ist weg → Loop beendet.
            if tx.send(input).is_err() {
                break;
            }
        }
    }
}

#[cfg(all(test, unix, feature = "onion-terminal"))]
mod tests {
    use std::{future::Future, io, pin::Pin, sync::Arc};

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::app::remote_terminal::{TerminalConnectionFactory, TerminalSource, Workspace};

    struct UnusedSource;

    impl TerminalConnectionFactory for UnusedSource {
        fn select<'a>(
            &'a self,
            _: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn TerminalSource>, String>> + Send + 'a>>
        {
            Box::pin(async { Err("the reader fixture opens no remote socket".into()) })
        }

        fn open_receipts(
            &self,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            Vec<crate::app::remote_terminal::SavedTerminalOpen>,
                            String,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            Box::pin(async { Err("the reader fixture opens no receipt store".into()) })
        }

        fn recover_open<'a>(
            &'a self,
            _: &'a str,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<crate::app::remote_terminal::TerminalOpenLookup, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Err("the reader fixture cannot recover a terminal".into()) })
        }
    }

    #[tokio::test]
    async fn retired_capture_does_not_consume_a_second_tty_event() {
        let (wake, _) = crate::frame_requester::frame_channel();
        let workspace = Workspace::new(
            Arc::new(UnusedSource),
            tokio::runtime::Handle::current(),
            wake,
        );
        let capture = workspace.capture();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let mut running = Some((rx, workspace));
        let mut reads = 0;
        read_input(tx, HardKill::inert(), Some(capture), || {
            reads += 1;
            // The TTY owner can quit while its reader is already in read().
            drop(running.take());
            if reads <= 2 {
                Ok(Some(Event::Key(KeyEvent::new(
                    KeyCode::Char('x'),
                    KeyModifiers::NONE,
                ))))
            } else {
                Err(io::Error::from(io::ErrorKind::UnexpectedEof))
            }
        });
        assert_eq!(reads, 1, "the retired capture kept reading the TTY");
    }

    #[test]
    #[ignore = "run in a disposable pseudo-terminal with no input"]
    fn dropping_the_reader_owner_releases_a_silent_pty() -> Result<(), Box<dyn std::error::Error>> {
        let _terminal = crate::app::TerminalGuard::enter()?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let reader = spawn_input_reader(tx, HardKill::inert(), None);
        assert!(!rx.is_closed(), "the TTY reader should hold the sender");
        drop(reader);
        assert!(rx.is_closed(), "the old TTY reader still holds the sender");
        Ok(())
    }
}
