//! Gate 2: Privilegienbudget je Binary.
//!
//! # Verantwortungsbereich
//! Bildet für jedes überwachte Binary die **vollständige Abhängigkeitshülle**
//! und prüft sie gegen die deklarierte Berechtigungsklasse. Ein
//! unprivilegiertes Binary darf nichts erreichen, das eine erhöhte Fähigkeit
//! braucht.
//!
//! Die DoD-Binaries: `harw-sentinel` (unprivilegiert), `harw-probe-fs`
//! (unverfügbar, ohne Capabilities), `harw-probe-bpf` (`CAP_BPF`), seit PL-100 WP1.8
//! `harw-probe-netlink` (`CAP_AUDIT_READ`), `harw-warden`, `harw-escalator`
//! (einschließlich `harw-dod-approve`) und das Wartungsprogramm
//! `harw-escalator-audit`. Außerhalb der DoD-Domäne gehören die beiden
//! Produkt-Helfer `harw-agent-runner` und `harw-job-exec` dazu.
//!
//! # Warum die *Hülle* und nicht die direkten Abhängigkeiten
//! Eine Fähigkeit wandert über transitive Kanten. Ein Sensor, der nur
//! `harw-dod-readfs` nennt, aber über drei Ecken `harw-dod-bpf` erreicht,
//! zieht dessen Ladefähigkeit ins Binary — und die Rechtematrix behauptet
//! weiterhin die kleine Klasse.
//!
//! # Was dieses Gate nicht prüft
//! Ob das Binary die Fähigkeit zur Laufzeit **tatsächlich** anfordert. Es
//! prüft, was es anfordern *könnte*.
//!
//! # Woher die Fähigkeitszuordnung kommt
//! `harw-dod-cap::Capability` ist reine **Laufzeitinformation**: ein Sensor
//! bindet seine Fähigkeit über `SensorHandle::new(id, Capability::...)` in
//! einer `impl`-Methode (z. B. `ThermalSensor::CAPABILITY`,
//! `AuditBackend::capability()`, `harw_dod_bpf::REQUIRED_CAPABILITY`). Aus
//! `Cargo.toml` allein ist das nicht ablesbar — zwei Crates mit identischer
//! Abhängigkeitsliste können unterschiedliche Fähigkeiten binden.
//!
//! Vor dieser Tabelle wurden zwei Alternativen geprüft und verworfen:
//! - **`[package.metadata]` in den Sensor-`Cargo.toml`s**: keine einzige
//!   Sensor-Crate im Workspace trägt einen solchen Abschnitt (geprüft per
//!   Volltextsuche über alle `Cargo.toml`-Dateien). Es gibt nichts
//!   Bestehendes, das sich lesen ließe, ohne selbst erst eingeführt zu
//!   werden — und eine neu eingeführte Metadaten-Konvention wäre exakt so
//!   pflegeintensiv wie die Tabelle unten, nur an vierzehn Stellen verstreut
//!   statt an einer.
//! - **Ein greifbares Quelltextmuster** (z. B. eine Marker-Konstante mit
//!   festem Namen wie `CAPABILITY`): existiert bei elf der vierzehn Sensoren
//!   (`const CAPABILITY: Capability = ...`), aber nicht einheitlich — die
//!   BPF-Sensoren exportieren `REQUIRED_CAPABILITY` auf Modulebene, die
//!   `authlog`-Crate wählt die Fähigkeit erst zur Laufzeit zwischen zwei
//!   Backends. Ein Parser, der Quelltext nach einem Konstantennamen
//!   durchsucht, wäre kein Cargo-Metadaten-Ersatz mehr, sondern ein
//!   Mini-Compiler für Rust-Quelltext — mehr Fläche für stille Fehler als
//!   die Tabelle, die er ersetzen sollte.
//!
//! Es bleibt also bei einer **handgepflegten Tabelle**
//! ([`CRATE_PRIVILEGE`]) — ausdrücklich benannt, nicht versteckt: das ist
//! genau die Machtstruktur, gegen die das frühere Schreibbereichs-Gate mit gutem Grund
//! antritt ("ein unvollständiges Prüfinstrument ist schlechter als keins,
//! weil es Sicherheit suggeriert"). Der Unterschied, der diese Tabelle
//! rechtfertigt, ist die nächste Sektion.
//!
//! # Warum eine unbekannte Crate ein Verstoß ist
//! Die Schreibbereichstabelle des früheren Schreibbereichs-Gates scheiterte, weil eine
//! **fehlende Zeile als "kein Problem" galt** — sechzehn Lücken blieben
//! unbemerkt, weil Schweigen dort Zustimmung bedeutete. Diese Tabelle macht
//! das Gegenteil zur Regel: [`lookup_privilege`] liefert `None` für jede
//! nicht eingetragene Crate, und [`evaluate`] behandelt `None` **immer** als
//! Verstoß, nie als Freigabe. Eine neue Sensor-Crate, die in der Hülle eines
//! der DoD-Binaries auftaucht, ohne hier eingetragen zu sein, macht das
//! Gate rot — nicht grün. Die Tabelle darf unvollständig sein; sie darf nur
//! nicht **schweigend** unvollständig sein.
//!
//! # Geltungsbereich der Hülle: nur interne, produktive Kanten
//! Die Hülle folgt normalen, internen `[dependencies]`. [`run`] ergänzt
//! `CrateNode::deps` um aufgelöste Paketnamen und alle Zielplattformen,
//! da der Escalator seine Abhängigkeiten nur für Linux deklariert.
//! Drei bewusste Ausschlüsse:
//!
//! - **`dev_deps` zählt nicht.** `harw-macros` hängt in `[dev-dependencies]`
//!   von `harw-tools`, `harw-observe`, `harw-dod-cap` (und weiteren) ab —
//!   eine dokumentierte zyklische Ausnahme für Positivtests/`trybuild`
//!   (siehe `harw-macros/Cargo.toml`). Eine Dev-Abhängigkeit landet nicht im
//!   ausgelieferten Binary; sie in die Hülle zu ziehen, röte dieses Gate aus
//!   einem Grund, der keiner ist, und noch schlimmer: über `harw-macros`
//!   hinge praktisch jedes Binary zyklisch an praktisch jeder anderen Crate.
//! - **`build_deps` zählt nicht**, aus demselben Grund: ein Build-Skript
//!   läuft zur Bauzeit des Hosts, nicht im ausgelieferten Binary, und trägt
//!   dort keine Fähigkeit.
//! - **`external_deps` zählt nicht.** Das ist die Frage, die
//!   `gate_edges.rs`s `PURE_CRATES`-Prüfung für `harw-lens-rank` stellt
//!   ("erreicht die Hülle eine I/O-fähige *externe* Bibliothek wie `jiff`
//!   oder `tokio`?") — eine berechtigte, aber **andere** Frage als diese
//!   hier. Dieses Gate fragt: "deklariert eine *Sensor-Crate dieses
//!   Workspace* eine erhöhte `Capability`?", und `Capability` ist
//!   ausschließlich internes Vokabular. Externe Crates wie `rustix`,
//!   `landlock` oder `clap` nehmen an diesem Vokabular nicht teil; sie hier
//!   pauschal als "unbekannt = Verstoß" zu behandeln, würde jedes der
//!   Binaries allein durch seine Laufzeitbibliotheken rot färben, ohne dass
//!   das etwas über die *Sensor*-Fähigkeit aussagt, um die es hier geht. Für
//!   die Lieferketten-Frage ("ist eine externe Crate an sich riskant?")
//!   trägt dieser Workspace bereits `deny.toml`.
//!
//! # Proc-Macros
//! `harw-macros` (`[lib] proc-macro = true`) taucht in der Hülle von
//! `harw-sentinel` und `harw-probe-fs` auf ([`CrateNode`] unterscheidet
//! Proc-Macro-Crates nicht von gewöhnlichen Bibliotheks-Crates — dieses
//! Merkmal wird von `harw-code-graph` nicht erfasst). Sie ist in
//! [`CRATE_PRIVILEGE`] dennoch geführt, und zwar als [`RequiredPrivilege::Unprivileged`]:
//! ein Proc-Macro läuft während der Kompilierung des *abhängigen* Crates,
//! nicht im ausgelieferten Binary, und bindet dort keinen `SensorHandle` und
//! keine `Capability` — es erzeugt zur Bauzeit Quelltext, der das täte. Sie
//! aus der Hülle herauszunehmen wäre eleganter, ist aber mit den Feldern von
//! [`CrateNode`] nicht unterscheidbar von einer echten Laufzeitabhängigkeit;
//! sie stattdessen explizit als unprivilegiert einzutragen erreicht dieselbe
//! Wirkung, ohne eine neue Fähigkeit des Graphen vorauszusetzen.
//!
//! # `harw-agent-runner`: unprivilegiert, aber außerhalb der DoD-Tabelle
//! `harw-agent-runner` (R10 Wave 4, `docs/adr/0001-agent-compiler.md`) ist
//! kein DoD-Sensorbinary: es liegt im Produkt-Workspace, hängt an keiner
//! Stelle von `harw-dod/` oder einer `harw-dod-*`-Crate ab (geprüft: sein
//! einziger Pfad zu `harw-core-bridge`/`harw-runtime` führt nie über
//! `harw-dod-signals` oder eine andere DoD-Crate — siehe die Kommentare in
//! `harw-runtime/Cargo.toml`), und seine Hülle zieht dutzende gewöhnliche
//! Produkt-Crates (`harw-runtime`, `harwness-sdk`, `harw-registry-defaults`,
//! deren jeweilige Abhängigkeiten, …), die niemals eine `Capability`
//! binden — dieses Vokabular existiert nur innerhalb der DoD-Sensor-Familie.
//!
//! Alle diese Produkt-Crates einzeln in [`CRATE_PRIVILEGE`] einzutragen wäre
//! keine Sicherheitsaussage, nur eine sehr lange Abschreibübung: keine von
//! ihnen kann strukturell eine `Capability` deklarieren, weil sie nicht Teil
//! des DoD-Workspace sind, in dem `Capability` überhaupt existiert. Deshalb
//! trägt [`MonitoredBinary`] ein zweites Feld, [`UnlistedCratePolicy`]:
//! - [`UnlistedCratePolicy::Violation`] (unverändertes Verhalten, für die
//!   DoD-Binaries): eine nicht eingetragene Crate ist ein Verstoß —
//!   siehe Abschnitt „Warum eine unbekannte Crate ein Verstoß ist".
//! - [`UnlistedCratePolicy::DefaultUnprivileged`] (beide Produkt-Helfer):
//!   eine nicht eingetragene Crate zählt als [`RequiredPrivilege::Unprivileged`]
//!   statt als Verstoß.
//!
//! Das schwächt die Prüfung **nicht** für die Crates, auf die es ankommt: Ein
//! `harw-dod-*`-Sensor mit echter `Capability` (z. B. `harw-dod-bpf`) steht
//! bereits explizit mit seiner erhöhten Klasse in [`CRATE_PRIVILEGE`] — er
//! ist nicht "unlisted", also greift `DefaultUnprivileged` für ihn gar nicht,
//! und `BinaryBudget::Unprivileged` lässt ihn weiterhin nicht durch. Sollte
//! `harw-agent-runner` (heute strukturell unmöglich) je eine Kante zu einer
//! solchen Crate bekommen, bleibt das ein Verstoß. `DefaultUnprivileged`
//! senkt also nur die Pflege-Last für strukturell harmlose Produkt-Crates,
//! nie die Prüftiefe für die DoD-Capability-Domäne.
//!
//! # Fehlendes Binary
//! Die DoD-Binaries liegen unter `harw-dod/crates/`, `harw-agent-runner`
//! an der Repo-Wurzel; seit PL-60 sind alle Members **eines** Workspace,
//! den [`run`] über [`super::load_all_workspaces`] lädt. Fehlt eines davon trotzdem im
//! Graphen, ist das ein **Verstoß**, kein Hinweis: ein Binary, das das Gate
//! nicht sieht, kann es nicht prüfen, und genau dieser Zustand hat das Gate
//! früher rot-ohne-Befund bzw. mit „Gerüst"-Hinweisen stehen lassen, als nur
//! `.` geladen wurde. Ein vorhandenes Binary zählt in `checked`, auch wenn
//! seine interne Hülle leer ist — eine leere Hülle liegt trivial im Budget
//! und ist eine echte Aussage. [`missing_binaries`] liefert die fehlenden
//! Namen für Tests und Meldungen.
//!
//! # Warum keine neue Abhängigkeit auf `harw-dod-cap`
//! Dieses Gate bräuchte inhaltlich `harw_dod_cap::CapabilityClass` — aber
//! `xtask` hängt bislang ausschließlich von `harw-code-graph` ab, exakt
//! deshalb, weil beide Gates ohne Subprozess auskommen sollen (siehe
//! `xtask/Cargo.toml`-Kommentar). `harw-dod-cap` ist eine Laufzeit-Crate für
//! Sensoren, kein Analysewerkzeug; sie als Compile-Abhängigkeit eines
//! CI-Gates einzuziehen, nur um ein Vier-Varianten-Enum wiederzuverwenden,
//! wäre eine neue Abhängigkeit für eine Konstante. Stattdessen spiegelt
//! dieses Modul die Klassifikation lokal als [`RequiredPrivilege`] —
//! namentlich und in der Bedeutung deckungsgleich mit
//! `harw_dod_cap::CapabilityClass`, aber ohne den Cargo-Kantenzug. Diese
//! Datei fügt **keine neue Abhängigkeit** zu `xtask/Cargo.toml` hinzu.
//!
//! # Zählen
//! `checked` zählt geprüfte Binärpakete. `harw-escalator` und das zweite
//! Programm `harw-dod-approve` haben dieselbe Cargo-Hülle und zählen einmal.
//! Ein Gate, das schweigend nichts tut, ist von einem grünen nicht zu
//! unterscheiden.
//!
//! # Stand
//! Knoten **AW0-10b**: gelandet. [`evaluate`] prüft gegen konstruierte
//! Graphen (siehe `tests`); [`run`] liest den Wurzel-Workspace (inklusive
//! DoD-Domäne) über `harw-code-graph`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use harw_code_graph::{CrateNode, WorkspaceGraph};

use super::{GateReport, arch::ManifestEdges};

/// Lokaler Spiegel von `harw_dod_cap::CapabilityClass` — siehe Moduldoku,
/// Abschnitt „Warum keine neue Abhängigkeit auf `harw-dod-cap`".
///
/// # Description
/// Die Fähigkeitsklasse, die eine einzelne Crate in ihrer Hülle mitbringen
/// kann. Deckungsgleich in Bedeutung und Variantenzahl mit
/// `harw_dod_cap::CapabilityClass`, aber ohne Compile-Abhängigkeit auf jene
/// Crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredPrivilege {
    /// Reines Lesen aus `/proc` oder `/sys`, oder eine reine Vokabular-/
    /// Zugriffsschicht ohne eigene Kernel-Fähigkeit.
    Unprivileged,
    /// Erfordert einen Netlink-Socket (z. B. `AUDIT`).
    Netlink,
    /// Erfordert Dateisystem-Beobachtung (fanotify/inotify).
    FileWatch,
    /// Erfordert das Laden eines BPF-Programms in den Kernel.
    Bpf,
}

impl RequiredPrivilege {
    /// Menschlich lesbare Kennung dieser Fähigkeitsklasse für Verstoßmeldungen.
    ///
    /// # Description
    /// Bewusst an reale Linux-Capability-/Deployment-Namen angelehnt statt an
    /// die internen Rust-Bezeichner: `Netlink` erscheint als
    /// `CAP_AUDIT_READ` (die Fähigkeit, die einen lesenden `AUDIT`-Netlink-
    /// Socket öffnet), `FileWatch` als `CAP_SYS_ADMIN` (deckungsgleich mit
    /// der von `harw-probe-fs` deklarierten Klasse) und `Bpf` als `CAP_BPF`
    /// (deckungsgleich mit `harw-probe-bpf`). Wer eine Verstoßmeldung im CI
    /// liest, muss ohne Rust-Kenntnis verstehen, welche reale Fähigkeit
    /// gemeint ist.
    ///
    /// # Returns
    /// Einen statischen, nicht-leeren Bezeichner.
    ///
    /// # Errors
    /// Keine — totale, panikfreie Funktion.
    ///
    /// # Examples
    /// ```text
    /// RequiredPrivilege::Bpf.label() == "CAP_BPF"
    /// ```
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Unprivileged => "unprivilegiert",
            Self::Netlink => "CAP_AUDIT_READ",
            Self::FileWatch => "CAP_SYS_ADMIN",
            Self::Bpf => "CAP_BPF",
        }
    }
}

/// Die deklarierte Berechtigungsklasse eines der überwachten Binaries —
/// die Spalte „Klasse" aus dem Auftrag dieses Knotens.
///
/// # Description
/// Bestimmt, welche [`RequiredPrivilege`]-Werte ein Binary in seiner Hülle
/// tragen darf ([`Self::allows`]). Anders als [`RequiredPrivilege`] ist dies
/// kein Spiegel eines fremden Typs, sondern originär: kein Sensor deklariert
/// je "ich bin CAP_SYS_ADMIN", das ist eine Eigenschaft des *Binaries*, nicht
/// einer einzelnen Fähigkeit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryBudget {
    /// Keine erhöhte Sensor-Fähigkeit, auch für die Freigabe und Audit-Helfer.
    Unprivileged,
    /// `harw-probe-bpf`: `CAP_BPF` allein.
    CapBpf,
    /// `harw-probe-netlink`: `CAP_AUDIT_READ` allein — die Fähigkeit, die
    /// der lesenden Audit-Multicast-Gruppe (`AUDIT_NLGRP_READLOG`) beitreten
    /// lässt; weder `CAP_AUDIT_CONTROL` noch `CAP_AUDIT_WRITE`.
    CapAuditRead,
    /// `harw-warden`: authentifiziert über einen systemd-Socket
    /// (`SO_PEERCRED`), kein Netz, keine der vierzehn Sensor-Fähigkeiten.
    SystemdSocketNoNet,
}

impl BinaryBudget {
    /// Menschlich lesbare Kennung dieser Budgetklasse für Verstoßmeldungen.
    ///
    /// # Description
    /// Wörtlich die Klassenbezeichnung aus dem Auftrag dieses Knotens, damit
    /// eine Verstoßmeldung ohne Nachschlagen in dieser Datei verständlich
    /// ist.
    ///
    /// # Returns
    /// Einen statischen, nicht-leeren Bezeichner.
    ///
    /// # Errors
    /// Keine — totale, panikfreie Funktion.
    ///
    /// # Examples
    /// ```text
    /// BinaryBudget::SystemdSocketNoNet.label() == "systemd-Socket, kein Netz"
    /// ```
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Unprivileged => "unprivilegiert",
            Self::CapBpf => "CAP_BPF",
            Self::CapAuditRead => "CAP_AUDIT_READ",
            Self::SystemdSocketNoNet => "systemd-Socket, kein Netz",
        }
    }

    /// Ob eine Crate mit der Fähigkeit `required` in diesem Budget zulässig ist.
    ///
    /// # Description
    /// Jedes Budget erlaubt [`RequiredPrivilege::Unprivileged`] uneingeschränkt.
    /// `CapBpf` erlaubt zusätzlich
    /// [`RequiredPrivilege::Bpf`]; `CapAuditRead` zusätzlich
    /// [`RequiredPrivilege::Netlink`] (die Fähigkeit, für die
    /// `harw-probe-netlink` existiert: die Socket-Crate `harw-dod-netlink`,
    /// deren `socket::NetlinkAuditSource::open` an `AUDIT_NLGRP_READLOG`
    /// bindet, und `harw-dod-authlog` mit `Capability::ReadAuditNetlink`).
    /// `SystemdSocketNoNet` erlaubt ausschließlich `Unprivileged` —
    /// `harw-warden` hält keine der vierzehn Sensor-Fähigkeiten, und „kein
    /// Netz" schließt insbesondere [`RequiredPrivilege::Netlink`] aus.
    /// `RequiredPrivilege::Netlink` liegt in genau einem Budget,
    /// `CapAuditRead`; kein anderes Binary deklariert eine Netlink-Fähigkeit
    /// als seine eigene.
    ///
    /// # Arguments
    /// - `required` (`RequiredPrivilege`): die Fähigkeit, die eine erreichte
    ///   Crate mitbringt.
    ///
    /// # Returns
    /// `true`, wenn `required` innerhalb dieses Budgets liegt.
    ///
    /// # Errors
    /// Keine — totale, panikfreie Funktion.
    ///
    /// # Examples
    /// ```text
    /// BinaryBudget::Unprivileged.allows(RequiredPrivilege::FileWatch) == false
    /// BinaryBudget::CapAuditRead.allows(RequiredPrivilege::Netlink) == true
    /// ```
    #[must_use]
    pub const fn allows(&self, required: RequiredPrivilege) -> bool {
        match self {
            Self::Unprivileged | Self::SystemdSocketNoNet => {
                matches!(required, RequiredPrivilege::Unprivileged)
            }
            Self::CapBpf => matches!(
                required,
                RequiredPrivilege::Unprivileged | RequiredPrivilege::Bpf
            ),
            Self::CapAuditRead => matches!(
                required,
                RequiredPrivilege::Unprivileged | RequiredPrivilege::Netlink
            ),
        }
    }
}

/// Wie [`evaluate`] eine Crate behandelt, die in [`CRATE_PRIVILEGE`] fehlt —
/// siehe Moduldoku, Abschnitt „`harw-agent-runner`: unprivilegiert, aber
/// außerhalb der DoD-Tabelle".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlistedCratePolicy {
    /// Unverändertes Verhalten: eine fehlende Zeile ist immer ein Verstoß,
    /// nie eine stille Freigabe. Gilt für die DoD-Binaries.
    Violation,
    /// Nur für Binaries außerhalb der DoD-Capability-Domäne, deren Hülle
    /// strukturell keine `harw-dod-*`-Crate erreichen kann: eine fehlende
    /// Zeile zählt als [`RequiredPrivilege::Unprivileged`]. Eine Crate, die
    /// explizit mit einer erhöhten Klasse in [`CRATE_PRIVILEGE`] steht, ist
    /// davon unberührt — sie ist nicht „unlisted" und bleibt ein Verstoß,
    /// wenn das Budget sie nicht erlaubt.
    DefaultUnprivileged,
}

/// Eines der überwachten Binaries samt seinem deklarierten Budget.
///
/// # Description
/// Ein Eintrag in [`MONITORED_BINARIES`]. Der Binary-Name ist zugleich der
/// Crate-Name im Workspace-Graphen (`CrateNode::name`).
#[derive(Debug, Clone, Copy)]
pub struct MonitoredBinary {
    /// Crate-/Binary-Name, wie er im Workspace-Graphen steht.
    pub name: &'static str,
    /// Die deklarierte Berechtigungsklasse dieses Binaries.
    pub budget: BinaryBudget,
    /// Wie eine in [`CRATE_PRIVILEGE`] fehlende, aus diesem Binary heraus
    /// erreichte Crate gewertet wird.
    pub unlisted_policy: UnlistedCratePolicy,
}

/// Die Binaries dieses Knotens samt ihrer Klasse aus dem Auftrag: die
/// DoD-Binaries (seit PL-100 WP1.8 einschließlich `harw-probe-netlink`)
/// plus, seit R10 Wave 4, `harw-agent-runner` und, seit R11,
/// `harw-job-exec`.
pub const MONITORED_BINARIES: &[MonitoredBinary] = &[
    MonitoredBinary {
        name: "harw-sentinel",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    MonitoredBinary {
        name: "harw-probe-fs",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    MonitoredBinary {
        name: "harw-probe-bpf",
        budget: BinaryBudget::CapBpf,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    // PL-100 WP1.8 (O11): Audit-Netlink-Sonde, push-only zum Sentinel wie
    // `harw-probe-bpf`. Hülle: `harw-dod-netlink` (Socket-Crate) und
    // `harw-dod-authlog` (beide Netlink) plus Vokabular — keine BPF- oder
    // FileWatch-Crate.
    MonitoredBinary {
        name: "harw-probe-netlink",
        budget: BinaryBudget::CapAuditRead,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    MonitoredBinary {
        name: "harw-warden",
        budget: BinaryBudget::SystemdSocketNoNet,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    // Die Unit beschränkt den Escalator auf AF_UNIX und leere Capability-Sets.
    // Das zweite Programm harw-dod-approve teilt die Pakethülle. Die
    // Signierberechtigung bleibt beim Dienst, die Ausführung beim Warden.
    MonitoredBinary {
        name: "harw-escalator",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    // Eigenständiger Journalabgleich ohne Sensorrechte oder Operator-Entscheid.
    MonitoredBinary {
        name: "harw-escalator-audit",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::Violation,
    },
    // R10 Wave 4 (docs/adr/0001-agent-compiler.md): Produkt-Workspace-
    // Binary außerhalb der DoD-Capability-Domäne — siehe Moduldoku.
    MonitoredBinary {
        name: "harw-agent-runner",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::DefaultUnprivileged,
    },
    // R11: Job-Trampolin (`harw-job-exec`), ersetzt `pre_exec`. Es *senkt*
    // nur eigene Rechte (NO_NEW_PRIVS, Capability-Drop, Landlock, rlimits)
    // und tritt einer delegierten cgroup bei — nichts davon braucht eine
    // erhöhte Fähigkeit. Hülle: `harw-job-core`/`harw-job-linux` plus deren
    // Produkt-Abhängigkeiten, keine `harw-dod-*`-Crate — deshalb wie
    // `harw-agent-runner` behandelt.
    MonitoredBinary {
        name: "harw-job-exec",
        budget: BinaryBudget::Unprivileged,
        unlisted_policy: UnlistedCratePolicy::DefaultUnprivileged,
    },
];

/// Die handgepflegte Crate-→-Fähigkeit-Zuordnung — siehe Moduldoku,
/// Abschnitt „Woher die Fähigkeitszuordnung kommt". Jede hier fehlende
/// interne DoD-Crate braucht in [`evaluate`] ein exklusives Binärpaket
/// als Eigentümer, sonst ist sie ein Verstoß.
///
/// Gruppiert nach Fähigkeit, nicht alphabetisch, damit ein neuer Eintrag an
/// der richtigen Stelle landet statt irgendwo im Alphabet.
pub const CRATE_PRIVILEGE: &[(&str, RequiredPrivilege)] = &[
    // --- Unprivilegierte Sensoren (Capability::class() == Unprivileged) ---
    ("harw-dod-cpu", RequiredPrivilege::Unprivileged),
    ("harw-dod-thermal", RequiredPrivilege::Unprivileged),
    ("harw-dod-memory", RequiredPrivilege::Unprivileged),
    ("harw-dod-blockio", RequiredPrivilege::Unprivileged),
    ("harw-dod-netcounters", RequiredPrivilege::Unprivileged),
    ("harw-dod-gpu", RequiredPrivilege::Unprivileged),
    ("harw-dod-cgroup", RequiredPrivilege::Unprivileged),
    ("harw-dod-container", RequiredPrivilege::Unprivileged),
    ("harw-dod-listener", RequiredPrivilege::Unprivileged),
    ("harw-dod-scanreport", RequiredPrivilege::Unprivileged),
    ("harw-dod-workspace", RequiredPrivilege::Unprivileged),
    // PL-100 WP1.8 (O11): Offline-RustSec-Sensor; bindet
    // `Capability::ReadWorkspaceGraph` (Klasse Unprivileged,
    // `harw-dod-cap/src/capability.rs`) und liest nur Lockfiles und einen
    // lokalen advisory-db-Checkout im übergebenen `ReadScope`.
    ("harw-dod-advisory", RequiredPrivilege::Unprivileged),
    // --- Zugriffs-/Vokabularschichten (keine eigene Capability) ---
    ("harw-dod-cap", RequiredPrivilege::Unprivileged),
    // Reine Vokabularschicht (Netzbereiche, Egress-Ziele) ohne eigene
    // `Capability`-Deklaration — wie `harw-dod-cap` und `harw-dod-signals`.
    // Fehlte hier und hätte `harw-probe-bpf` fälschlich als Verstoß gemeldet,
    // sobald dessen Hülle sie über `harw-dod-flow` erreicht. Gemeldet von AW7-01d.
    ("harw-sandbox", RequiredPrivilege::Unprivileged),
    ("harw-dod-signals", RequiredPrivilege::Unprivileged),
    ("harw-dod-readfs", RequiredPrivilege::Unprivileged),
    ("harw-dod-sentinel", RequiredPrivilege::Unprivileged),
    // Reines serde-Vokabular der Container-Instanzen (Kennung, Labels,
    // Image-Digest, Lebenszyklus) ohne E/A und ohne eigene
    // `Capability`-Deklaration. Liegt seit PL-100 WP1.8 in der
    // Sentinel-Hülle: `harw-sentinel` → `harw-dod-container` →
    // `harw-container-model`.
    ("harw-container-model", RequiredPrivilege::Unprivileged),
    ("harw-dod-netpolicy", RequiredPrivilege::Unprivileged),
    ("harw-dod-warden", RequiredPrivilege::Unprivileged),
    ("harw-dod-warden-proto", RequiredPrivilege::Unprivileged),
    // PL-100 WP 3.0 (Leitprinzip I8): das signierfreie Warden-Vokabular
    // (Aktionen, Stufe, Ablehnung, Ziele, kanonische Kodierung), aus
    // `harw-dod-warden-proto` herausgelöst und dort re-exportiert. Reine
    // Werttypen über `harw-types`/`serde`/`jiff`: keine `Capability`, kein
    // Syscall, kein I/O. `harw-warden` erreicht es über
    // `harw-dod-warden-proto`.
    ("harw-dod-warden-types", RequiredPrivilege::Unprivileged),
    ("harw-dod-escalate", RequiredPrivilege::Unprivileged),
    // `harw-sentinel` wertet seit kurzem im Poll-Loop Regeln über
    // `harw_dod_rules::run_rules` aus (vorher lief die Regelauswertung
    // nirgends) — deshalb liegt `harw-dod-rules` überhaupt erst in der
    // Sentinel-Hülle. Die Crate liest ausschließlich bereits gesammelte
    // `SecurityEvent`/`HostSample`-Werte (siehe `rule.rs`, `engine.rs`,
    // `rules/*.rs`) und erzeugt daraus `Finding<S>` — kein Dateizugriff,
    // kein Syscall, kein Netz. Der einzige `std::net`-Import
    // (`rules/egress_flow.rs`) ist `IpAddr` als reiner Werttyp für den
    // Adressvergleich gegen `NetworkScope`, kein offener Socket. Keine
    // eigene `Capability`-Deklaration im Quelltext gefunden — unprivilegiert.
    ("harw-dod-rules", RequiredPrivilege::Unprivileged),
    // Kommt transitiv über `harw-dod-rules::confidence` (Aufruf von
    // `epistemic_confidence_for`) in die Sentinel-Hülle. Liefert nur eine
    // Konfidenzskala (`Confidence`) und deren Konvertierung aus einer
    // `Hardness`/`Severity`-Eingabe — reine Werttypen und `serde`/`jiff`-
    // Zeitstempel, kein Dateizugriff, kein Netz, kein Syscall. Unprivilegiert.
    ("harw-research", RequiredPrivilege::Unprivileged),
    // --- Kern-/Hilfscrates, tatsächlich in den heutigen Hüllen gesehen ---
    ("harw-code-graph", RequiredPrivilege::Unprivileged),
    ("harw-home", RequiredPrivilege::Unprivileged),
    ("harw-macros", RequiredPrivilege::Unprivileged), // Proc-Macro, siehe Moduldoku.
    ("harw-observe", RequiredPrivilege::Unprivileged),
    ("harw-observe-file", RequiredPrivilege::Unprivileged),
    ("harw-observe-prom", RequiredPrivilege::Unprivileged),
    ("harw-observe-otlp", RequiredPrivilege::Unprivileged),
    ("harw-types", RequiredPrivilege::Unprivileged),
    // Leaf-Crate für `ContentDigest` (blake3 + serde), aus `harw-types`
    // herausgelöst und dort re-exportiert — reine Berechnung, kein I/O.
    ("harw-digest", RequiredPrivilege::Unprivileged),
    // Gemeinsamer Escaper für angreiferbeeinflussten Text (PL-100 WP0.8):
    // reine Zeichenklassifikation und `String`-Aufbau, keine Abhängigkeit,
    // kein I/O, kein Syscall. Erreicht über `harw-sentinel` (Export) und
    // `harw-dod-procmon` (`comm`-Escaping in `harw-probe-bpf`).
    ("harw-untrusted-text", RequiredPrivilege::Unprivileged),
    // --- Erst sichtbar, seit die Gates Produkt- und DoD-Workspace zusammen
    // laden (vorher endete jede Hülle an der Workspace-Grenze). Je Crate den
    // Quelltext auf `Capability::`, Netlink/Socket, fanotify/inotify, BPF,
    // `capset`/`prctl` und Mount-Aufrufe durchsucht: kein Treffer. ---
    // Berechtigungs-Vokabular und dessen Algebra (`Permission`,
    // `AuthorityContext`); liest höchstens eine übergebene Richtliniendatei
    // mit `std::fs`, ohne erhöhte Fähigkeit.
    ("harw-authority", RequiredPrivilege::Unprivileged),
    // Erzeugt Shell-Completion-Skripte (`clap_complete`) und schreibt sie in
    // Dateien unter dem Home-Verzeichnis des Aufrufers — gewöhnliche
    // Benutzer-I/O.
    ("harw-completions", RequiredPrivilege::Unprivileged),
    // Parst und validiert die DoD-Systemkonfiguration; öffnet sie per
    // symlinkfreiem Descriptor-Walk (`rustix::fs`) und prüft Eigentum und
    // Modus — Lesen, keine Capability.
    ("harw-dod-config", RequiredPrivilege::Unprivileged),
    // Symlinkfeste Datei-Grundbausteine (`openat2`, atomares Schreiben,
    // Rechteprüfung über `geteuid`) — gewöhnliche Dateisystem-Syscalls.
    ("harw-fsutil", RequiredPrivilege::Unprivileged),
    // Aufbewahrungs-Sweeps (`harw-retention`): lstat, `read_dir` und `unlink`
    // regulärer Dateien unter einem übergebenen Verzeichnis mit
    // `std::fs`, ohne Symlink-Folgen. Kein `Capability::`, kein Socket, keine
    // Beobachtung, kein BPF, kein Mount — gewöhnliche Benutzer-I/O.
    ("harw-retention", RequiredPrivilege::Unprivileged),
    // --- Netlink (Capability::class() == Netlink) ---
    // Konservativ: `AuditBackend` trägt `Capability::ReadAuditNetlink`; das
    // (laut eigener Moduldoku bewusst nicht existierende) Journal-Backend
    // wäre unprivilegiert, zählt hier aber nicht — die Crate kann die
    // höhere Fähigkeit anfordern, und genau das prüft dieses Gate ("was sie
    // anfordern könnte", nicht was sie im Standardfall tut).
    ("harw-dod-authlog", RequiredPrivilege::Netlink),
    // Die Socket-Crate selbst: `socket::NetlinkAuditSource::open` bindet
    // einen `AUDIT`-Netlink-Socket an `AUDIT_NLGRP_READLOG` und braucht dafür
    // `CAP_AUDIT_READ` (`harw-dod-netlink/src/socket.rs`). Wie
    // `harw-dod-bpf` für `harw-probe-bpf` trägt die Crate mit der
    // privilegierten Operation die Klasse — nicht nur ihr Abbildungs-Nutzer
    // `harw-dod-authlog`. Vor PL-100 WP1.8 vorläufig unprivilegiert
    // eingestuft; damit hätte ein unprivilegiertes Binary den Audit-Socket
    // öffnen können, ohne dass das Gate es bemerkt.
    ("harw-dod-netlink", RequiredPrivilege::Netlink),
    // --- FileWatch (Capability::class() == FileWatch) ---
    ("harw-dod-fsmon", RequiredPrivilege::FileWatch),
    // --- Bpf (Capability::class() == Bpf) ---
    ("harw-dod-bpf", RequiredPrivilege::Bpf),
    ("harw-dod-procmon", RequiredPrivilege::Bpf),
    ("harw-dod-flow", RequiredPrivilege::Bpf),
];

/// Schlägt die Fähigkeitsklasse einer Crate in [`CRATE_PRIVILEGE`] nach.
///
/// # Description
/// Lineare Suche über eine Tabelle mit derzeit rund drei Dutzend Einträgen —
/// ein `HashMap` wäre hier vorzeitige Optimierung für eine Tabelle, die
/// einmal je Gate-Lauf komplett durchlaufen wird.
///
/// # Arguments
/// - `name` (`&str`): der Crate-Name, wie er im Workspace-Graphen steht.
///
/// # Returns
/// `Some(RequiredPrivilege)`, wenn `name` eingetragen ist, sonst `None` —
/// [`evaluate`] prüft exklusiv gebundene Hilfsbibliotheken vor dem Aufruf.
///
/// # Errors
/// Keine — totale, panikfreie Funktion.
///
/// # Examples
/// ```text
/// lookup_privilege("harw-dod-bpf") == Some(RequiredPrivilege::Bpf)
/// lookup_privilege("irgendeine-neue-crate") == None
/// ```
#[must_use]
fn lookup_privilege(name: &str) -> Option<RequiredPrivilege> {
    CRATE_PRIVILEGE
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, class)| *class)
}

/// Die Namen aller überwachten Binaries, die im Graphen fehlen.
///
/// # Description
/// Öffentlich, damit Tests dasselbe Urteil abfragen können, das
/// [`evaluate`] als Verstoß meldet — siehe Moduldoku, Abschnitt „Fehlendes
/// Binary".
///
/// # Arguments
/// - `graph` (`&WorkspaceGraph`): der zu prüfende Workspace-Graph.
///
/// # Returns
/// Die Namen aus [`MONITORED_BINARIES`], die im Graphen nicht vorkommen, in
/// der Reihenfolge der Tabelle.
///
/// # Errors
/// Keine — totale, panikfreie Funktion.
///
/// # Examples
/// ```text
/// // Auf dem zusammengeführten Produkt- + DoD-Graphen:
/// missing_binaries(&graph) == Vec::<&str>::new()
/// ```
#[must_use]
pub fn missing_binaries(graph: &WorkspaceGraph) -> Vec<&'static str> {
    MONITORED_BINARIES
        .iter()
        .filter(|spec| graph.get(spec.name).is_none())
        .map(|spec| spec.name)
        .collect()
}

/// Alle über `deps` (nur reguläre, interne, produktive Kanten) von `binary`
/// aus erreichbaren Crates, je mit der kürzesten Kette dorthin.
///
/// # Description
/// Breitensuche (FIFO-Warteschlange), damit die zurückgegebene Kette für
/// jede erreichte Crate die **kürzeste** ist — die knappste, damit die
/// Verstoßmeldung sich auf das Wesentliche beschränkt. Folgt bewusst weder
/// `dev_deps` noch `build_deps` noch `external_deps` — siehe Moduldoku,
/// Abschnitt „Geltungsbereich der Hülle". `binary` selbst erscheint nicht in
/// der Ergebnisliste, wohl aber als erstes Glied jeder Kette.
///
/// # Arguments
/// - `binary` (`&str`): Name des Wurzel-Crates (eines der überwachten Binaries).
/// - `by_name` (`&HashMap<&str, &CrateNode>`): alle Crates des Graphen,
///   indiziert nach Name, für O(1)-Nachschlagen während der Suche.
///
/// # Returns
/// Paare aus erreichtem Crate-Namen und der Kette (`binary` eingeschlossen,
/// erreichte Crate als letztes Glied) dorthin, in Entdeckungsreihenfolge.
///
/// # Errors
/// Keine — totale Funktion; ein unbekannter `binary`-Name liefert eine leere
/// Liste (kein Knoten, keine Kanten).
///
/// # Examples
/// ```text
/// // Graph: a -> b -> c
/// reachable_with_chain("a", &by_name)
///     == vec![("b", vec!["a", "b"]), ("c", vec!["a", "b", "c"])]
/// ```
#[must_use]
fn reachable_with_chain(
    binary: &str,
    by_name: &HashMap<&str, &CrateNode>,
) -> Vec<(String, Vec<String>)> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
    let mut reached = Vec::new();

    if let Some(node) = by_name.get(binary) {
        for dep in &node.deps {
            queue.push_back((dep.clone(), vec![binary.to_owned(), dep.clone()]));
        }
    }

    while let Some((name, chain)) = queue.pop_front() {
        if !visited.insert(name.clone()) {
            continue;
        }
        reached.push((name.clone(), chain.clone()));
        if let Some(node) = by_name.get(name.as_str()) {
            for dep in &node.deps {
                if !visited.contains(dep) {
                    let mut extended = chain.clone();
                    extended.push(dep.clone());
                    queue.push_back((dep.clone(), extended));
                }
            }
        }
    }

    reached
}

/// Führt Gate 2 aus.
///
/// # Description
/// Lädt den Wurzel-Workspace (inklusive DoD-Domäne) über
/// [`super::load_all_workspaces`] (kein `cargo`-Subprozess) und delegiert
/// die eigentliche Prüfung an [`evaluate`].
///
/// # Returns
/// Einen [`GateReport`] mit der Zahl der gefundenen und geprüften Binaries
/// und den gefundenen Verstößen — ein fehlendes Binary ist einer davon.
///
/// # Errors
/// Wenn der Workspace-Graph nicht gelesen werden kann
/// (kaputtes oder fehlendes `Cargo.toml`). Ein **Verstoß** ist dagegen kein
/// `Err`, sondern erscheint im Bericht: das Gate hat dann erfolgreich
/// geprüft und etwas gefunden.
///
/// # Examples
/// ```text
/// // In xtask/src/gates.rs:
/// let report = privileges::run()?;
/// println!("{}", report.summary());
/// ```
pub fn run() -> Result<GateReport, String> {
    let repo = Path::new(".");
    let mut graph = super::load_all_workspaces(repo)?;
    let (root, packages) = super::operator_decision::load_manifests(repo)?;
    include_runtime_edges(&mut graph, &ManifestEdges::runtime(&root, &packages));
    Ok(evaluate(&graph))
}

/// Ergänzt normale Pfad- und Zielkanten unter ihrer Cargo-Paketidentität.
/// Die ursprünglichen Graphkanten bleiben auch bei abweichenden Aliasen erhalten.
fn include_runtime_edges(graph: &mut WorkspaceGraph, manifests: &ManifestEdges) {
    for node in &mut graph.crates {
        if let Some(deps) = manifests.deps_of(&node.name) {
            for dep in deps {
                if manifests.deps_of(dep).is_some() && !node.deps.contains(dep) {
                    node.deps.push(dep.clone());
                }
            }
        }
    }
}

/// Prüft einen bereits geladenen Graphen.
///
/// # Description
/// Getrennt von [`run`], damit die Prüfung gegen einen **konstruierten**
/// Graphen möglich ist — wie in `gate_edges.rs`. Für jedes in
/// [`MONITORED_BINARIES`] gelistete, im Graphen vorhandene Binary wird die
/// vollständige Hülle
/// ([`reachable_with_chain`]) gebildet. Für jede erreichte Crate gilt die
/// exklusive Zuordnung oder [`CRATE_PRIVILEGE`]. Fehlt beides, ist das ein Verstoß
/// (Moduldoku, „Warum eine unbekannte Crate ein Verstoß ist"); ist die
/// Fähigkeit außerhalb des Budgets ([`BinaryBudget::allows`]), ebenfalls.
/// Ein im Graphen fehlendes Binary ist ein eigener Verstoß und erhöht
/// `checked` nicht (Moduldoku, „Fehlendes Binary").
///
/// # Arguments
/// - `graph` (`&WorkspaceGraph`): der zu prüfende Abhängigkeitsgraph.
///
/// # Returns
/// Den Bericht mit der Zahl der geprüften Binaries und den gefundenen
/// Verstößen, je einer als Zeile mit Binary, Budget, erreichter Crate und
/// der vollständigen Kette dorthin.
///
/// # Errors
/// Keine — totale, panikfreie Funktion; [`Self`] ist hier nicht anwendbar,
/// diese Funktion gibt immer `Ok`-artig einen [`GateReport`] zurück (kein
/// `Result`).
///
/// # Examples
/// ```text
/// let report = evaluate(&graph);
/// assert!(report.is_green() || !report.violations.is_empty());
/// ```
#[must_use]
pub fn evaluate(graph: &WorkspaceGraph) -> GateReport {
    let by_name: HashMap<&str, &CrateNode> =
        graph.crates.iter().map(|c| (c.name.as_str(), c)).collect();

    let mut violations = Vec::new();
    let mut checked = 0usize;

    let missing = missing_binaries(graph);
    for spec in MONITORED_BINARIES {
        if missing.contains(&spec.name) {
            violations.push(format!(
                "{} ({}) ist nicht im Workspace-Graphen — das Binary kann nicht geprüft \
                 werden (steht es in den members der Wurzel-Cargo.toml?)",
                spec.name,
                spec.budget.label()
            ));
            continue;
        }
        checked += 1;

        for (crate_name, chain) in reachable_with_chain(spec.name, &by_name) {
            let chain_str = chain.join(" → ");
            // Keine globale Freigabe für diese internen Hilfsbibliotheken.
            // Die Leiter wertet Befunde aus, der Audit-Teil gleicht das
            // geschützte Journal mit Warden-Belegen ab. Beide binden keine
            // Sensor-Fähigkeit. Netfilter bleibt ausschließlich beim Warden.
            let owner = match crate_name.as_str() {
                "harw-dod-ladder" | "harw-escalator-audit" => Some("harw-escalator"),
                "harw-dod-nft" => Some("harw-warden"),
                _ => None,
            };
            if let Some(owner) = owner {
                if spec.name != owner {
                    violations.push(format!(
                        "{} erreicht {crate_name} über {chain_str} — nur {owner} zugelassen",
                        spec.name
                    ));
                }
                continue;
            }
            match lookup_privilege(&crate_name) {
                None if spec.unlisted_policy == UnlistedCratePolicy::DefaultUnprivileged => {
                    // Siehe Moduldoku, „harw-agent-runner …": nur für
                    // Binaries außerhalb der DoD-Capability-Domäne. Eine
                    // Crate mit einer echten, erhöhten Klasse steht bereits
                    // in CRATE_PRIVILEGE und landet nie in diesem Zweig.
                }
                None => {
                    violations.push(format!(
                        "{} ({}) erreicht '{}' über {} — keine Fähigkeitszuordnung \
                         hinterlegt: eine unbekannte Crate in der Hülle zählt als Verstoß, \
                         kein stilles Durchwinken",
                        spec.name,
                        spec.budget.label(),
                        crate_name,
                        chain_str
                    ));
                }
                Some(required) if !spec.budget.allows(required) => {
                    violations.push(format!(
                        "{} ({}) erreicht {} ({}) über {}",
                        spec.name,
                        spec.budget.label(),
                        crate_name,
                        required.label(),
                        chain_str
                    ));
                }
                Some(_) => {}
            }
        }
    }

    GateReport {
        name: "privileges",
        checked,
        violations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn node(name: &str, deps: &[&str]) -> CrateNode {
        CrateNode {
            name: name.to_owned(),
            version: "0.0.0".to_owned(),
            manifest_path: PathBuf::from(format!("{name}/Cargo.toml")),
            dir: PathBuf::from(name),
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            dev_deps: Vec::new(),
            build_deps: Vec::new(),
            external_deps: Vec::new(),
            is_leaf: deps.is_empty(),
            level: 0,
        }
    }

    /// Graph genau aus `crates`, ohne Ergänzung — für die Fälle, in denen
    /// ein Binary fehlen soll.
    fn bare_graph(crates: Vec<CrateNode>) -> WorkspaceGraph {
        WorkspaceGraph {
            root: PathBuf::from("."),
            crates,
        }
    }

    /// Graph aus `crates`, ergänzt um jedes nicht genannte Binary aus
    /// [`MONITORED_BINARIES`] als Knoten ohne Abhängigkeiten. Ein fehlendes
    /// Binary ist ein Verstoß; die Tests, die eine einzelne Kante prüfen,
    /// brauchen deshalb alle im Graphen.
    fn graph(mut crates: Vec<CrateNode>) -> WorkspaceGraph {
        for spec in MONITORED_BINARIES {
            if !crates.iter().any(|c| c.name == spec.name) {
                crates.push(node(spec.name, &[]));
            }
        }
        bare_graph(crates)
    }

    #[test]
    fn test_evaluate_unprivileged_binary_reaching_bpf_crate_is_a_violation() {
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-cpu", "harw-dod-bpf"]),
            node("harw-dod-cpu", &[]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert_eq!(report.checked, MONITORED_BINARIES.len());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-sentinel (unprivilegiert)")
                    && v.contains("harw-dod-bpf (CAP_BPF)")
                    && v.contains("harw-sentinel → harw-dod-bpf")
            }),
            "Meldung muss Binary, Klasse, Ziel-Crate und Kette nennen: {:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_same_binary_without_bpf_edge_is_green() {
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-cpu"]),
            node("harw-dod-cpu", &[]),
        ]);

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_crate_missing_from_mapping_is_a_violation() {
        let g = graph(vec![
            node("harw-sentinel", &["harw-brandneue-sensor-crate"]),
            node("harw-brandneue-sensor-crate", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-brandneue-sensor-crate") && v.contains("keine Fähigkeitszuordnung")
            }),
            "eine nicht eingetragene Crate muss als Verstoß erscheinen: {:?}",
            report.violations
        );
    }

    #[test]
    fn test_escalator_audit_and_warden_helpers_are_exclusive() {
        let allowed = graph(vec![
            node(
                "harw-escalator",
                &["harw-dod-ladder", "harw-escalator-audit"],
            ),
            node("harw-warden", &["harw-dod-nft"]),
        ]);
        assert!(evaluate(&allowed).is_green());

        let denied = graph(vec![
            node("harw-escalator", &["harw-dod-nft", "unknown-sensor"]),
            node("harw-escalator-audit", &["harw-dod-netlink"]),
            node(
                "harw-sentinel",
                &["harw-escalator-audit", "harw-dod-ladder"],
            ),
        ]);
        let report = evaluate(&denied);
        for chain in [
            "harw-escalator → harw-dod-nft",
            "harw-escalator → unknown-sensor",
            "harw-escalator-audit → harw-dod-netlink",
            "harw-sentinel → harw-escalator-audit",
            "harw-sentinel → harw-dod-ladder",
        ] {
            assert!(
                report.violations.iter().any(|v| v.contains(chain)),
                "{chain}"
            );
        }
    }

    #[test]
    fn test_target_runtime_edges_resolve_inherited_aliases() -> Result<(), toml::de::Error> {
        let root = toml::from_str(
            "[workspace.dependencies]\nbpf = { package = 'harw-dod-bpf', path = 'b' }",
        )?;
        let packages = vec![
            (
                "harw-escalator".to_owned(),
                toml::from_str(
                    "[target.'cfg(unix)'.dependencies]\naudit = { package = 'harw-escalator-audit' }",
                )?,
            ),
            (
                "harw-escalator-audit".to_owned(),
                toml::from_str(
                    "[target.'cfg(unix)'.dependencies]\nbpf.workspace = true\n\
                     [target.'cfg(unix)'.build-dependencies]\nharw-dod-netlink = '1'\n\
                     [dev-dependencies]\nharw-dod-fsmon = '1'",
                )?,
            ),
            ("harw-dod-bpf".to_owned(), toml::Table::new()),
            ("harw-dod-netlink".to_owned(), toml::Table::new()),
            ("harw-dod-fsmon".to_owned(), toml::Table::new()),
        ];
        let mut g = graph(Vec::new());
        include_runtime_edges(&mut g, &ManifestEdges::runtime(&root, &packages));
        let report = evaluate(&g);
        assert_eq!(report.violations.len(), 2, "{report:?}");
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-escalator → harw-escalator-audit → harw-dod-bpf")
            })
        );
        Ok(())
    }

    #[test]
    fn test_evaluate_missing_binary_is_a_violation_and_not_counted() {
        // Nur harw-sentinel ist im Graphen; alle anderen Binaries fehlen
        // vollständig — genau der Zustand, als die Gates nur `.` luden.
        let g = bare_graph(vec![
            node("harw-sentinel", &["harw-dod-cpu"]),
            node("harw-dod-cpu", &[]),
        ]);

        let report = evaluate(&g);

        assert!(
            !report.is_green(),
            "ein fehlendes Binary darf nicht grün sein"
        );
        assert_eq!(
            report.checked, 1,
            "nur harw-sentinel wurde tatsächlich geprüft"
        );
        assert_eq!(
            missing_binaries(&g),
            vec![
                "harw-probe-fs",
                "harw-probe-bpf",
                "harw-probe-netlink",
                "harw-warden",
                "harw-escalator",
                "harw-escalator-audit",
                "harw-agent-runner",
                "harw-job-exec"
            ]
        );
        assert_eq!(report.violations.len(), 8, "{:?}", report.violations);
        assert!(
            report
                .violations
                .iter()
                .all(|v| v.contains("nicht im Workspace-Graphen")),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_binary_without_dependencies_is_checked_not_skipped() {
        // Ein vorhandenes Binary mit leerer interner Hülle liegt trivial im
        // Budget — das ist eine Aussage, kein „nicht geprüft".
        let g = graph(Vec::new());

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
        assert!(missing_binaries(&g).is_empty());
    }

    #[test]
    fn test_evaluate_dev_dependency_on_privileged_crate_does_not_count() {
        let mut sentinel = node("harw-sentinel", &["harw-dod-cpu"]);
        sentinel.dev_deps = vec!["harw-dod-bpf".to_owned()];
        let g = graph(vec![
            sentinel,
            node("harw-dod-cpu", &[]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(
            report.is_green(),
            "Dev-Abhängigkeiten landen nicht im ausgelieferten Binary: {:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_build_dependency_on_privileged_crate_does_not_count() {
        let mut sentinel = node("harw-sentinel", &["harw-dod-cpu"]);
        sentinel.build_deps = vec!["harw-dod-bpf".to_owned()];
        let g = graph(vec![
            sentinel,
            node("harw-dod-cpu", &[]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(
            report.is_green(),
            "Build-Abhängigkeiten laufen zur Bauzeit, nicht im Binary: {:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_transitive_edge_over_three_hops_is_found() {
        // Nicht direkt: harw-sentinel -> harw-dod-cpu -> harw-dod-thermal -> harw-dod-bpf.
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-cpu"]),
            node("harw-dod-cpu", &["harw-dod-thermal"]),
            node("harw-dod-thermal", &["harw-dod-bpf"]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert_eq!(
            report.violations.len(),
            1,
            "nur die eine Bpf-Kante ist ein Verstoß: {:?}",
            report.violations
        );
        assert!(
            report.violations[0]
                .contains("harw-sentinel → harw-dod-cpu → harw-dod-thermal → harw-dod-bpf"),
            "die transitive Kette muss vollständig benannt werden: {:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_unavailable_filesystem_probe_has_no_filewatch_budget() {
        let g = graph(vec![
            node("harw-probe-fs", &["harw-dod-fsmon"]),
            node("harw-dod-fsmon", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_filesystem_probe_reaching_bpf_is_a_violation() {
        let g = graph(vec![
            node("harw-probe-fs", &["harw-dod-bpf"]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("harw-probe-fs (unprivilegiert)") && v.contains("CAP_BPF")),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_cap_bpf_allows_bpf_is_green() {
        let g = graph(vec![
            node("harw-probe-bpf", &["harw-dod-bpf"]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_systemd_socket_reaching_netlink_is_a_violation() {
        let g = graph(vec![
            node("harw-warden", &["harw-dod-authlog"]),
            node("harw-dod-authlog", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-warden (systemd-Socket, kein Netz)")
                    && v.contains("harw-dod-authlog (CAP_AUDIT_READ)")
            }),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_empty_graph_is_red_with_zero_checked() {
        let report = evaluate(&bare_graph(Vec::new()));

        assert!(!report.is_green(), "leerer Graph prüft nichts (G-102)");
        assert_eq!(report.checked, 0);
        assert_eq!(
            report.violations.len(),
            MONITORED_BINARIES.len(),
            "{:?}",
            report.violations
        );
        assert_eq!(
            missing_binaries(&bare_graph(Vec::new())).len(),
            MONITORED_BINARIES.len()
        );
    }

    #[test]
    fn test_evaluate_sentinel_reaching_dod_rules_and_research_is_green() {
        // Reproduziert die reale Verdrahtung: harw-sentinel -> harw-dod-rules
        // -> harw-research (transitiv über epistemic_confidence_for).
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-rules"]),
            node("harw-dod-rules", &["harw-research"]),
            node("harw-research", &[]),
        ]);

        let report = evaluate(&g);

        assert!(
            report.is_green(),
            "beide Crates sind unprivilegiert eingetragen: {:?}",
            report.violations
        );
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_agent_runner_reaching_unlisted_product_crate_is_green() {
        // harw-runtime, harwness-sdk & co. tauchen bewusst nicht in
        // CRATE_PRIVILEGE auf — DefaultUnprivileged trägt sie ohne
        // Tabellenpflege.
        let g = graph(vec![
            node("harw-agent-runner", &["harw-runtime", "harwness-sdk"]),
            node("harw-runtime", &[]),
            node("harwness-sdk", &[]),
        ]);

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_agent_runner_reaching_explicit_bpf_crate_is_still_a_violation() {
        // DefaultUnprivileged deckt nur *fehlende* Zeilen ab. Eine Crate mit
        // einer echten, erhöhten Klasse in CRATE_PRIVILEGE bleibt geprüft,
        // auch wenn harw-agent-runner sie (strukturell unmöglich) erreichen
        // würde.
        let g = graph(vec![
            node("harw-agent-runner", &["harw-dod-bpf"]),
            node("harw-dod-bpf", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-agent-runner (unprivilegiert)") && v.contains("CAP_BPF")
            }),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn test_lookup_privilege_finds_dod_rules_and_research_as_unprivileged() {
        assert_eq!(
            lookup_privilege("harw-dod-rules"),
            Some(RequiredPrivilege::Unprivileged)
        );
        assert_eq!(
            lookup_privilege("harw-research"),
            Some(RequiredPrivilege::Unprivileged)
        );
    }

    #[test]
    fn test_lookup_privilege_returns_none_for_unknown_and_some_for_known() {
        assert_eq!(
            lookup_privilege("harw-dod-bpf"),
            Some(RequiredPrivilege::Bpf)
        );
        assert_eq!(lookup_privilege("irgendeine-neue-crate"), None);
    }

    #[test]
    fn test_binary_budget_labels_match_the_task_table() {
        assert_eq!(BinaryBudget::Unprivileged.label(), "unprivilegiert");
        assert_eq!(BinaryBudget::CapBpf.label(), "CAP_BPF");
        assert_eq!(BinaryBudget::CapAuditRead.label(), "CAP_AUDIT_READ");
        assert_eq!(
            BinaryBudget::SystemdSocketNoNet.label(),
            "systemd-Socket, kein Netz"
        );
    }

    #[test]
    fn test_binary_budget_allows_unprivileged_everywhere() {
        for budget in [
            BinaryBudget::Unprivileged,
            BinaryBudget::CapBpf,
            BinaryBudget::CapAuditRead,
            BinaryBudget::SystemdSocketNoNet,
        ] {
            assert!(budget.allows(RequiredPrivilege::Unprivileged));
        }
    }

    /// Netlink liegt nur im Budget der Audit-Netlink-Sonde; jedes andere
    /// Budget lehnt es weiterhin ab.
    #[test]
    fn test_binary_budget_only_cap_audit_read_allows_netlink() {
        assert!(BinaryBudget::CapAuditRead.allows(RequiredPrivilege::Netlink));
        for budget in [
            BinaryBudget::Unprivileged,
            BinaryBudget::CapBpf,
            BinaryBudget::SystemdSocketNoNet,
        ] {
            assert!(!budget.allows(RequiredPrivilege::Netlink));
        }
    }

    /// `CAP_AUDIT_READ` ist genau Netlink: weder BPF noch fanotify.
    #[test]
    fn test_binary_budget_cap_audit_read_allows_only_unprivileged_and_netlink() {
        let budget = BinaryBudget::CapAuditRead;
        assert!(budget.allows(RequiredPrivilege::Unprivileged));
        assert!(budget.allows(RequiredPrivilege::Netlink));
        assert!(!budget.allows(RequiredPrivilege::Bpf));
        assert!(!budget.allows(RequiredPrivilege::FileWatch));
    }

    /// PL-100 WP1.8: die Audit-Netlink-Sonde wird überwacht, mit genau
    /// `CAP_AUDIT_READ` und ohne stilles Durchwinken unbekannter Crates.
    #[test]
    fn test_monitored_binaries_list_the_netlink_probe_with_cap_audit_read() {
        assert!(
            MONITORED_BINARIES.iter().any(|spec| {
                spec.name == "harw-probe-netlink"
                    && spec.budget == BinaryBudget::CapAuditRead
                    && spec.unlisted_policy == UnlistedCratePolicy::Violation
            }),
            "harw-probe-netlink fehlt oder trägt das falsche Budget"
        );
    }

    #[test]
    fn test_evaluate_cap_audit_read_allows_authlog_is_green() {
        // Die reale Form der Sonde: Netlink-Zugriff, Authlog-Abbildung,
        // Vokabular.
        let g = graph(vec![
            node(
                "harw-probe-netlink",
                &[
                    "harw-dod-netlink",
                    "harw-dod-authlog",
                    "harw-dod-cap",
                    "harw-dod-signals",
                    "harw-types",
                    "harw-completions",
                ],
            ),
            node("harw-dod-netlink", &["harw-dod-cap", "harw-macros"]),
            node(
                "harw-dod-authlog",
                &["harw-dod-netlink", "harw-dod-cap", "harw-dod-signals"],
            ),
            node("harw-dod-cap", &["harw-authority", "harw-types"]),
            node("harw-dod-signals", &["harw-observe", "harw-types"]),
            node("harw-authority", &["harw-types"]),
            node("harw-observe", &["harw-macros"]),
            node("harw-types", &["harw-digest"]),
            node("harw-completions", &["harw-macros"]),
            node("harw-digest", &[]),
            node("harw-macros", &[]),
        ]);

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_evaluate_cap_audit_read_reaching_bpf_or_filewatch_is_a_violation() {
        let g = graph(vec![
            node("harw-probe-netlink", &["harw-dod-bpf", "harw-dod-fsmon"]),
            node("harw-dod-bpf", &[]),
            node("harw-dod-fsmon", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        for capability in ["CAP_BPF", "CAP_SYS_ADMIN"] {
            assert!(
                report.violations.iter().any(|v| {
                    v.contains("harw-probe-netlink (CAP_AUDIT_READ)") && v.contains(capability)
                }),
                "{capability}: {:?}",
                report.violations
            );
        }
    }

    /// Die Socket-Crate trägt die Klasse selbst (wie `harw-dod-bpf`), nicht
    /// erst ihr Abbildungs-Nutzer `harw-dod-authlog`.
    #[test]
    fn test_lookup_privilege_classifies_the_netlink_socket_crate_as_netlink() {
        assert_eq!(
            lookup_privilege("harw-dod-netlink"),
            Some(RequiredPrivilege::Netlink)
        );
        assert_eq!(
            lookup_privilege("harw-dod-authlog"),
            Some(RequiredPrivilege::Netlink)
        );
    }

    /// Ein unprivilegiertes Binary, das direkt auf die Socket-Crate zeigt,
    /// könnte den Audit-Socket öffnen — Verstoß, auch ohne `harw-dod-authlog`.
    #[test]
    fn test_evaluate_sentinel_reaching_netlink_socket_crate_is_a_violation() {
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-netlink"]),
            node("harw-dod-netlink", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-sentinel (unprivilegiert)")
                    && v.contains("harw-dod-netlink (CAP_AUDIT_READ)")
            }),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn test_evaluate_systemd_socket_reaching_netlink_socket_crate_is_a_violation() {
        let g = graph(vec![
            node("harw-warden", &["harw-dod-netlink"]),
            node("harw-dod-netlink", &[]),
        ]);

        let report = evaluate(&g);

        assert!(!report.is_green());
        assert!(
            report.violations.iter().any(|v| {
                v.contains("harw-warden (systemd-Socket, kein Netz)")
                    && v.contains("harw-dod-netlink (CAP_AUDIT_READ)")
            }),
            "{:?}",
            report.violations
        );
    }

    /// Die Sonde braucht `harw-dod-authlog` nicht, um im Budget zu liegen:
    /// schon die Socket-Crate allein ist genau `CAP_AUDIT_READ`.
    #[test]
    fn test_evaluate_cap_audit_read_allows_netlink_socket_crate_alone() {
        let g = graph(vec![
            node("harw-probe-netlink", &["harw-dod-netlink"]),
            node("harw-dod-netlink", &["harw-dod-cap"]),
            node("harw-dod-cap", &[]),
        ]);

        let report = evaluate(&g);

        assert!(report.is_green(), "{:?}", report.violations);
        assert_eq!(report.checked, MONITORED_BINARIES.len());
    }

    #[test]
    fn test_lookup_privilege_classifies_advisory_as_unprivileged_sensor() {
        assert_eq!(
            lookup_privilege("harw-dod-advisory"),
            Some(RequiredPrivilege::Unprivileged)
        );
        // Wie die übrigen unprivilegierten Sensoren: im Sentinel zulässig.
        let g = graph(vec![
            node("harw-sentinel", &["harw-dod-advisory"]),
            node(
                "harw-dod-advisory",
                &["harw-dod-cap", "harw-dod-readfs", "harw-untrusted-text"],
            ),
            node("harw-dod-cap", &[]),
            node("harw-dod-readfs", &[]),
            node("harw-untrusted-text", &[]),
        ]);
        let report = evaluate(&g);
        assert!(report.is_green(), "{:?}", report.violations);
    }
}
