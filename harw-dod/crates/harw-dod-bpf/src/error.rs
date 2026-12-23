//! Fehler der eBPF-Ladeschicht: bewusst inhaltsfrei, wie `harw_dod_cap::SensorError`.
//!
//! # Verantwortungsbereich
//! [`BpfError`] ist der eine Fehlertyp dieser Crate. Jede Variante trägt
//! genau so viel Kontext, wie zum Unterscheiden der Fälle nötig ist — keine
//! Rohbytes, keine Pfade, keine gelesenen Zeilen. Das gilt insbesondere für
//! [`BpfError::MalformedEvent`]: ein zu kurzer oder falsch geformter
//! Ereignispuffer erzeugt diese Variante, nie eine Meldung, die den Puffer
//! selbst zitiert.
//!
//! `Display`, `Debug`, `std::error::Error` und die `From`-Konvertierung für
//! [`BpfError::Io`] entstehen über `#[derive(harw_macros::HarwError)]`
//! (Muster: `harw-dod-cap/src/error.rs`). Kein `anyhow`, kein `thiserror`.
//!
//! A failed load, attach or event-map step is reported as
//! [`BpfError::ProgramStepFailed`]: which program, which step and the system
//! error number, so a refused start can be understood from the log alone.
//! The `aya` error text itself is never carried, because it can contain
//! paths and verifier output.
//!
//! # Exportierte Typen
//! [`BpfError`], [`BpfResult`] (vom Makro erzeugter Typalias),
//! [`BpfStepFailure`], [`BpfLoadStep`], [`BpfProgramLabel`].
//!
//! # Nebenläufigkeit
//! Reine Daten ohne innere Veränderlichkeit: `Send + Sync`.
//!
//! # Examples
//! ```rust
//! use harw_dod_bpf::error::BpfError;
//!
//! let err = BpfError::CapabilityUnavailable;
//! assert_eq!(err.to_string(), "bpf capability is unavailable on this host");
//! ```

use std::fmt;

use harw_macros::HarwError;

use crate::contract::{
    EXEC_PROGRAM_NAME, EXIT_PROGRAM_NAME, TCP_V4_CONNECT_PROGRAM_NAME, TCP_V6_CONNECT_PROGRAM_NAME,
};

// System error numbers (Linux) that describe a passing condition; see
// `BpfStepFailure::is_permanent`.
const EINTR: i32 = 4;
const EAGAIN: i32 = 11;
const ENOMEM: i32 = 12;
const EBUSY: i32 = 16;
const ENFILE: i32 = 23;
const EMFILE: i32 = 24;

/// The step at which bringing up one program failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BpfLoadStep {
    /// Parsing the object, creating its maps, reading the kernel BTF, or
    /// loading the program into the kernel.
    Load,
    /// Attaching the loaded program to its kernel hook.
    Attach,
    /// Taking and mapping the `EVENTS` ring buffer.
    EventMap,
}

impl fmt::Display for BpfLoadStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Load => "load",
            Self::Attach => "attach",
            Self::EventMap => "event map",
        })
    }
}

/// The fixed, content-free name of one of the four v1 programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BpfProgramLabel {
    /// Process start.
    Exec,
    /// Process end.
    Exit,
    /// TCP connect over IPv4.
    TcpV4,
    /// TCP connect over IPv6.
    TcpV6,
}

impl BpfProgramLabel {
    /// The label of a contract program name.
    ///
    /// # Arguments
    /// - `name` (`&str`): one of the `*_PROGRAM_NAME` constants of
    ///   [`crate::contract`].
    ///
    /// # Returns
    /// `None` for any other name, so an unknown name never reaches a message.
    #[must_use]
    pub fn from_program_name(name: &str) -> Option<Self> {
        match name {
            EXEC_PROGRAM_NAME => Some(Self::Exec),
            EXIT_PROGRAM_NAME => Some(Self::Exit),
            TCP_V4_CONNECT_PROGRAM_NAME => Some(Self::TcpV4),
            TCP_V6_CONNECT_PROGRAM_NAME => Some(Self::TcpV6),
            _ => None,
        }
    }
}

impl fmt::Display for BpfProgramLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Exec => "exec",
            Self::Exit => "exit",
            Self::TcpV4 => "tcp v4",
            Self::TcpV6 => "tcp v6",
        })
    }
}

/// Which program failed at which step, and with which system error number.
///
/// Content-free: two closed enums and a number, never a path, a program
/// byte or verifier output.
///
/// # Examples
/// ```rust
/// use harw_dod_bpf::{BpfLoadStep, BpfProgramLabel, BpfStepFailure};
///
/// let failure = BpfStepFailure {
///     program: BpfProgramLabel::Exec,
///     step: BpfLoadStep::Attach,
///     errno: Some(13),
/// };
/// assert_eq!(
///     failure.to_string(),
///     "bpf program exec failed at step attach: system error number 13"
/// );
/// assert!(failure.is_permanent());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BpfStepFailure {
    /// The affected program.
    pub program: BpfProgramLabel,
    /// The failing step.
    pub step: BpfLoadStep,
    /// The system error number, or `None` when the failure carries none
    /// (for example when the kernel BTF does not know the hook). `None` is
    /// never reported as zero.
    pub errno: Option<i32>,
}

impl BpfStepFailure {
    /// Whether an identical new attempt must be expected to fail as well.
    ///
    /// # Returns
    /// `false` only for interrupted, try-again, out-of-memory, busy and
    /// file-descriptor-limit errors. Everything else is permanent, also a
    /// missing error number: the loader then refused before a system call.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        !matches!(
            self.errno,
            Some(EINTR | EAGAIN | ENOMEM | EBUSY | ENFILE | EMFILE)
        )
    }
}

impl fmt::Display for BpfStepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "bpf program {} failed at step {}: ",
            self.program, self.step
        )?;
        match self.errno {
            Some(errno) => write!(f, "system error number {errno}"),
            None => f.write_str("no system error number"),
        }
    }
}

/// Fehler der eBPF-Ladeschicht.
///
/// # Description
/// Deckt zwei Quellen ab: den Ladeteil (`load`/`read_events` auf
/// [`crate::loader::BpfLoader`]) und den Formungsteil (`crate::event`'s
/// reine `&[u8]`-Deutungsfunktionen). [`Self::CapabilityUnavailable`] ist der
/// dokumentierte, lauffähige Fall eines Hosts ohne `CAP_BPF` — kein
/// Absturz, sondern ein Rückgabewert, den ein Sentinel als Degradierung
/// des Sensors meldet. [`Self::MalformedEvent`] ist **inhaltsfrei**: kein
/// Feldwert, kein Byte des betroffenen Puffers erscheint in der Meldung.
#[derive(Debug, HarwError)]
pub enum BpfError {
    /// A record uses a newer or otherwise unsupported explicit wire ABI.
    #[msg("bpf event uses an unsupported wire ABI version")]
    UnsupportedWireVersion,

    /// A record uses an event kind that this loader does not understand.
    #[msg("bpf event uses an unsupported wire event type")]
    UnsupportedWireEvent,

    /// The required BPF object contract or profile-map setup is absent. This
    /// is deliberately fatal before attaching any hook.
    #[msg("bpf program contract or profile setup is invalid")]
    InvalidProgramContract,

    /// The effective capability set does not satisfy the verified attach
    /// path. This never claims that `CAP_BPF` alone is enough.
    #[msg("bpf and tracing capabilities required by the attach path are unavailable")]
    AttachCapabilitiesUnavailable,
    /// Der Host bietet `CAP_BPF` (oder die Fähigkeit, ein Programm zu laden)
    /// nicht an.
    ///
    /// Wird von [`crate::loader::BpfLoader::load`] geliefert. Kein Fehler im
    /// Sinne eines Absturzes — der dokumentierte, lauffähige Betriebsfall
    /// eines Hosts ohne die Fähigkeit `harw_dod_cap::Capability::LoadBpfProgram`.
    /// Ein Sentinel meldet den betroffenen Sensor als degradiert, statt den
    /// Prozess scheitern zu lassen.
    #[msg("bpf capability is unavailable on this host")]
    CapabilityUnavailable,

    /// Ein Ereignispuffer aus dem Ringpuffer hat nicht die erwartete Form.
    ///
    /// Zum Beispiel kürzer als der feste Kopf-Bereich, oder ein Zeitstempel
    /// außerhalb des darstellbaren Bereichs. Wird ausschließlich vom
    /// Formungsteil (`crate::event`) geliefert. **Inhaltsfrei:** nennt nie
    /// die Länge, die Bytes oder den Inhalt des betroffenen Puffers.
    #[msg("bpf event buffer is malformed")]
    MalformedEvent,

    /// Der Programmrumpf konnte nicht von seiner Quelle gelesen werden.
    ///
    /// Liefert [`crate::spec::BpfProgramSource::resolve`], wenn die Quelle
    /// [`crate::spec::BpfProgramSource::Path`] ist und die Datei nicht lesbar
    /// ist. Betrifft **nie** [`crate::spec::BpfProgramSource::Embedded`] —
    /// eingebettete Bytes sind unfehlbar verfügbar.
    ///
    /// # Warum eine Tupel-Variante ohne eigenes `#[msg]`
    /// `#[derive(harw_macros::HarwError)]` erzeugt das `From`-Impl nur für
    /// eine Variante, die (a) `#[from]` auf sich selbst trägt und (b) genau
    /// ein unbenanntes Feld hat — auf einem benannten Feld ist `#[from]`
    /// inert. Ohne ein eigenes `#[msg]` bindet das Makro die eine gebundene
    /// Variable (`f0`) tatsächlich, indem es an `Display::fmt` des inneren
    /// Fehlers delegiert; mit einem `#[msg]`-Text ohne `{0}` bliebe `f0`
    /// ungenutzt und `-D warnings` schlüge auf `unused_variables` an.
    #[from]
    Io(std::io::Error),

    /// Der reale (`aya`-gestützte) Ladeteil ([`crate::real::RealBpfLoader`])
    /// konnte die Verlustzähler eines geladenen Objekts nicht lesen.
    ///
    /// Wird nur noch von [`crate::real::RealBpfLoader::loss_counters`]
    /// geliefert. Gescheiterte Lade-, Anheft- und Ringpuffer-Schritte meldet
    /// [`Self::ProgramStepFailed`]; der Meldungstext bleibt trotzdem
    /// unverändert, weil andere Crates ihn prüfen.
    ///
    /// **Inhaltsfrei:** `aya`s eigene Fehlertypen (`EbpfError`,
    /// `ProgramError`, `MapError`) dürfen laut CI-Gate an keiner
    /// öffentlichen Signatur dieser Crate erscheinen (siehe
    /// [`crate`]-Moduldoku, Abschnitt „Warum kein `aya`-Typ nach außen
    /// dringt“).
    #[msg("a real bpf loader failed to load, attach, or locate the event map of a program")]
    ProgramLoadFailed,

    /// One program of an object contract could not be loaded, attached, or
    /// connected to its event ring buffer.
    ///
    /// Returned by [`crate::real::RealBpfLoader::load_contract`]. The message
    /// names program, step and system error number and nothing else; see
    /// [`BpfStepFailure`]. There is no `source()`: the `aya` error stays
    /// inside the loader because its text can contain paths and verifier
    /// output.
    #[msg("{0}")]
    ProgramStepFailed(BpfStepFailure),

    /// [`crate::spec::BpfProgramKind::SocketFilter`] wird vom realen
    /// Ladeteil nicht unterstützt.
    ///
    /// `SocketFilter::attach` verlangt einen bereits offenen, vom Aufrufer
    /// besessenen Socket (`T: AsFd`), den eine generische Ladeschicht nicht
    /// besitzen darf — siehe [`crate::real`]-Moduldoku, Abschnitt „Was der
    /// reale Ladeteil nicht tut“, für die vollständige Begründung und die
    /// Bedingung, unter der das nachgeliefert werden könnte.
    #[msg("the real bpf loader does not support the SocketFilter program kind")]
    UnsupportedProgramKind,

    /// [`crate::loader::BpfLoader::read_events`] wurde mit einem Griff
    /// aufgerufen, den [`crate::real::RealBpfLoader`] nicht kennt — weder von
    /// [`crate::real::RealBpfLoader::load`] vergeben, noch (mehr) im
    /// internen Register vorhanden.
    #[msg("bpf handle is unknown to this loader")]
    UnknownHandle,

    /// The kernel rejected an incremental update of the `SCOPE_CGROUP_IDS`
    /// map of an already attached object (for example because the map is
    /// full).
    ///
    /// Content-free like every other variant. Entries applied before the
    /// failure stay applied; a [`crate::profile::ScopeDelta`] is idempotent,
    /// so the caller keeps its tracked scope unchanged and applies the
    /// re-planned delta in its next rescan.
    #[msg("bpf scope map update was rejected by the kernel")]
    ScopeMapUpdateFailed,
}

impl BpfError {
    /// Whether a start that ended with this error must not be retried.
    ///
    /// # Returns
    /// `true` only for [`Self::ProgramStepFailed`] with a permanent failure
    /// ([`BpfStepFailure::is_permanent`]). Missing capabilities and contract
    /// errors return `false` although they last: the probe degrades those
    /// sensors and keeps running instead of ending.
    #[must_use]
    pub fn is_permanent_start_failure(&self) -> bool {
        matches!(self, Self::ProgramStepFailed(failure) if failure.is_permanent())
    }
}

/// Bildet einen [`BpfError`] auf die passende `SensorError`-Variante ab.
///
/// # Description
/// **Die eine Wahrheit dieser Abbildung.** Sie stand zuvor in drei Kopien —
/// in `harw-dod-procmon`, `harw-dod-flow` und `harw-probe-bpf` —, jede als
/// private Funktion mit eigenem Doc-Kommentar, und alle drei brachen
/// gleichzeitig, als [`BpfError`] um drei Varianten wuchs. Genau das ist der
/// Grund, warum eine Regel nicht in Kopien lebt: sie driftet, und der Bruch
/// tritt an so vielen Stellen zugleich auf, wie es Kopien gibt.
///
/// Die Zuordnung folgt der **Dauerhaftigkeit** des Fehlers, nicht seiner
/// Herkunft:
///
/// - [`BpfError::CapabilityUnavailable`] → `SourceUnavailable`: ein Host ohne
///   `CAP_BPF` bekommt sie auch beim nächsten Versuch nicht.
/// - [`BpfError::ProgramLoadFailed`] → `SourceUnavailable`: die
///   Verlustzähler des geladenen Objekts sind nicht lesbar; ohne sie ist die
///   Quelle nicht belegbar vollständig.
/// - [`BpfError::ProgramStepFailed`] → `SourceUnavailable`: das Programm ist
///   nicht angeheftet, ein Sensor bekommt von ihm keine Ereignisse. Ob ein
///   neuer Start lohnt, sagt [`BpfError::is_permanent_start_failure`].
/// - [`BpfError::UnsupportedProgramKind`] → `SourceUnavailable`: ein
///   Programmtyp, den der Lader nicht kennt, wird ihm nicht bekannt.
/// - [`BpfError::UnknownHandle`] → `SourceUnavailable`: ein Sensor hält einen
///   Griff sein ganzes Leben lang unverändert; erkennt der Lader ihn nicht
///   mehr, scheitert jeder weitere Aufruf identisch.
/// - [`BpfError::MalformedEvent`] → `MalformedSource`: **kein**
///   `SourceUnavailable` — die Quelle ist erreichbar, ihr Inhalt ist es
///   nicht. Die Unterscheidung entscheidet, ob ein Sentinel den Sensor
///   abschaltet oder nur dieses eine Ereignis verwirft.
/// - [`BpfError::ScopeMapUpdateFailed`] → `SourceUnavailable`: the scope of
///   an attached object can no longer be kept current; the rescan path
///   reports it itself and never converts it into a `SensorError`.
/// - [`BpfError::Io`] wird unverändert durchgereicht.
///
/// # Arguments
/// - `err` (`BpfError`): der abzubildende Fehler der Ladeschicht.
///
/// # Returns
/// Die entsprechende `SensorError`-Variante.
///
/// # Examples
/// ```rust
/// use harw_dod_bpf::error::BpfError;
/// use harw_dod_cap::SensorError;
///
/// let mapped = SensorError::from(BpfError::UnsupportedProgramKind);
/// assert!(matches!(mapped, SensorError::SourceUnavailable));
/// ```
impl From<BpfError> for harw_dod_cap::SensorError {
    fn from(err: BpfError) -> Self {
        match err {
            BpfError::CapabilityUnavailable
            | BpfError::ProgramLoadFailed
            | BpfError::ProgramStepFailed(_)
            | BpfError::UnsupportedProgramKind
            | BpfError::UnknownHandle
            | BpfError::UnsupportedWireVersion
            | BpfError::UnsupportedWireEvent
            | BpfError::InvalidProgramContract
            | BpfError::AttachCapabilitiesUnavailable
            | BpfError::ScopeMapUpdateFailed => Self::SourceUnavailable,
            BpfError::MalformedEvent => Self::MalformedSource,
            BpfError::Io(io) => Self::Io(io),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BpfError, BpfLoadStep, BpfProgramLabel, BpfStepFailure};

    const fn failure(errno: Option<i32>) -> BpfStepFailure {
        BpfStepFailure {
            program: BpfProgramLabel::Exec,
            step: BpfLoadStep::Attach,
            errno,
        }
    }

    #[test]
    fn test_capability_unavailable_display_is_exact() {
        assert_eq!(
            BpfError::CapabilityUnavailable.to_string(),
            "bpf capability is unavailable on this host"
        );
    }

    #[test]
    fn test_malformed_event_display_is_exact_and_content_free() {
        let err = BpfError::MalformedEvent;
        assert_eq!(err.to_string(), "bpf event buffer is malformed");
        // Inhaltsfrei: die Meldung ist ein fester String ohne interpolierte
        // Felder, kann also strukturell keine Rohbytes enthalten.
    }

    #[test]
    fn test_io_variant_converts_from_std_io_error_via_from() {
        let source = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        let err: BpfError = source.into();
        assert!(matches!(err, BpfError::Io(_)));
    }

    #[test]
    fn test_io_display_delegates_to_inner_error_display() {
        let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let expected = source.to_string();
        let err = BpfError::Io(source);
        assert_eq!(err.to_string(), expected);
    }

    #[test]
    fn test_io_source_links_to_underlying_error() {
        let source = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = BpfError::Io(source);
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_capability_unavailable_and_malformed_event_have_no_source() {
        assert!(std::error::Error::source(&BpfError::CapabilityUnavailable).is_none());
        assert!(std::error::Error::source(&BpfError::MalformedEvent).is_none());
    }

    #[test]
    fn test_program_load_failed_display_is_exact_and_content_free() {
        assert_eq!(
            BpfError::ProgramLoadFailed.to_string(),
            "a real bpf loader failed to load, attach, or locate the event map of a program"
        );
        assert!(std::error::Error::source(&BpfError::ProgramLoadFailed).is_none());
    }

    #[test]
    fn test_unsupported_program_kind_display_is_exact() {
        assert_eq!(
            BpfError::UnsupportedProgramKind.to_string(),
            "the real bpf loader does not support the SocketFilter program kind"
        );
    }

    #[test]
    fn test_scope_map_update_failed_display_is_exact_and_content_free() {
        assert_eq!(
            BpfError::ScopeMapUpdateFailed.to_string(),
            "bpf scope map update was rejected by the kernel"
        );
        assert!(std::error::Error::source(&BpfError::ScopeMapUpdateFailed).is_none());
    }

    #[test]
    fn test_unknown_handle_display_is_exact() {
        assert_eq!(
            BpfError::UnknownHandle.to_string(),
            "bpf handle is unknown to this loader"
        );
    }

    #[test]
    fn test_program_step_failed_names_program_step_and_number_only() {
        for (program, step, errno, expected) in [
            (
                BpfProgramLabel::Exec,
                BpfLoadStep::Attach,
                Some(13),
                "bpf program exec failed at step attach: system error number 13",
            ),
            (
                BpfProgramLabel::Exec,
                BpfLoadStep::Attach,
                None,
                "bpf program exec failed at step attach: no system error number",
            ),
            (
                BpfProgramLabel::Exit,
                BpfLoadStep::Load,
                Some(1),
                "bpf program exit failed at step load: system error number 1",
            ),
            (
                BpfProgramLabel::TcpV4,
                BpfLoadStep::EventMap,
                Some(12),
                "bpf program tcp v4 failed at step event map: system error number 12",
            ),
            (
                BpfProgramLabel::TcpV6,
                BpfLoadStep::Load,
                None,
                "bpf program tcp v6 failed at step load: no system error number",
            ),
        ] {
            let err = BpfError::ProgramStepFailed(BpfStepFailure {
                program,
                step,
                errno,
            });
            assert_eq!(err.to_string(), expected);
            assert!(!err.to_string().contains('/'));
            assert!(std::error::Error::source(&err).is_none());
        }
    }

    #[test]
    fn test_program_label_knows_exactly_the_four_contract_names() {
        for (name, expected) in [
            (crate::EXEC_PROGRAM_NAME, Some(BpfProgramLabel::Exec)),
            (crate::EXIT_PROGRAM_NAME, Some(BpfProgramLabel::Exit)),
            (
                crate::TCP_V4_CONNECT_PROGRAM_NAME,
                Some(BpfProgramLabel::TcpV4),
            ),
            (
                crate::TCP_V6_CONNECT_PROGRAM_NAME,
                Some(BpfProgramLabel::TcpV6),
            ),
            ("not_a_dod_program", None),
            ("", None),
        ] {
            assert_eq!(BpfProgramLabel::from_program_name(name), expected);
        }
    }

    #[test]
    fn test_only_passing_conditions_are_not_permanent() {
        for errno in [Some(13), Some(1), Some(2), Some(22), None] {
            assert!(failure(errno).is_permanent(), "{errno:?}");
            assert!(BpfError::ProgramStepFailed(failure(errno)).is_permanent_start_failure());
        }
        for errno in [4, 11, 12, 16, 23, 24] {
            assert!(!failure(Some(errno)).is_permanent(), "{errno}");
            assert!(
                !BpfError::ProgramStepFailed(failure(Some(errno))).is_permanent_start_failure()
            );
        }
    }

    #[test]
    fn test_degrading_and_unrelated_errors_are_no_permanent_start_failure() {
        for err in [
            BpfError::AttachCapabilitiesUnavailable,
            BpfError::CapabilityUnavailable,
            BpfError::InvalidProgramContract,
            BpfError::ProgramLoadFailed,
        ] {
            assert!(!err.is_permanent_start_failure(), "{err}");
        }
    }

    #[test]
    fn test_program_step_failed_maps_to_source_unavailable() {
        let mapped =
            harw_dod_cap::SensorError::from(BpfError::ProgramStepFailed(failure(Some(13))));
        assert!(matches!(
            mapped,
            harw_dod_cap::SensorError::SourceUnavailable
        ));
    }
}
