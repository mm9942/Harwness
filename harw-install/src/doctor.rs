//! Diagnose-Checks („doctor") für die harw-Installation.
//!
//! Spezifikationsquelle: `docs/design/CONTRACT-setup-install.md`, Abschnitt
//! `harw-install / src/doctor.rs`.
//!
//! # Verantwortung
//! Dieses Modul besitzt die read-only Selbstdiagnose der Laufzeit- und
//! Installationsumgebung. Jeder Einzel-Check kapselt genau eine Prüfung und
//! liefert ein [`CheckOutcome`]. Das Modul delegiert die Umgebungserkennung an
//! [`crate::platform`] und die Service-Manager-Auswahl an
//! [`crate::service::detect_service_manager`]. Es führt keinerlei mutierende
//! Aktionen am System aus.
//!
//! # Exportierte Typen
//! - [`CheckOutcome`]: Ergebnis eines einzelnen Checks (Ok/Warn/Fail).
//! - [`DoctorCheck`]: Trait für einen benannten, ausführbaren Check.
//! - [`TrampolineCheck`]: reports a missing `harw-job-exec` trampoline
//!   (PL-97 E3).
//! - [`ExecutionChainCheck`] / [`execution_chain_checks`]: one check per
//!   readiness stage of the execution chain report (PL-97 E5).
//! - [`SharedWritableFoldersCheck`]: listet für alle beschreibbare Ordner im
//!   harw-Home, in denen harw keine Dateien aktualisiert.
//! - [`default_checks`]: baut die Standard-Check-Liste.
//! - [`RuntimeCompositionEvidence`]: beobachtbare Evidenz der Tool-Komposition.
//! - [`PlaintextSecretRefCheck`]: warnt vor unverschlüsselten Secret-Referenzen
//!   (`env:`/`file:`/`file-json:`) im aufgelösten Config-Universum.
//! - [`plaintext_secret_refs`]: reine Funktion, die solche Referenzen im
//!   bereits geladenen [`harw_config::ResolvedConfig`] aufzählt.
//! - [`run_all`]: führt eine Check-Liste aus und sammelt die Ergebnisse.
//!
//! # Fehlerbehandlung
//! Checks können nicht per `Result` fehlschlagen; ein negatives Prüfergebnis
//! wird als [`CheckOutcome::Warn`] oder [`CheckOutcome::Fail`] modelliert. Es
//! gibt daher keinen Error-Typ in diesem Modul.
//!
//! # Concurrency
//! Alle Check-Structs sind `Send + Sync`. Die meisten Checks sind read-only
//! über Environment-Snapshot oder Datei-Metadaten und halten keine Locks.
//! [`PlaintextSecretRefCheck`] liest zusätzlich die Config-Layer-Dateien
//! (`harw_home::config_layers`, `harw_config::discover_config`) — ebenfalls
//! read-only und ohne Locks. Der Aufruf ist von mehreren Threads aus sicher.
//!
//! # Examples
//! ```rust,no_run
//! use std::path::Path;
//! use harw_install::doctor::{default_checks, run_all};
//!
//! let checks = default_checks(Path::new("/home/u/.harw"));
//! for (id, outcome) in run_all(&checks) {
//!     println!("{id}: {outcome:?}");
//! }
//! ```

use std::path::{Path, PathBuf};

use harw_config::provider_toml::ProviderToml;
use harw_config::{ResolvedConfig, SecretRef};
use harw_home::bundle_manifest::{
    SharedWritableFolders, shared_writable_folders, shared_writable_remedy,
};

use crate::platform::{Os, Platform};
use crate::service::{ServiceKind, detect_service_manager};

/// Ergebnis eines einzelnen Diagnose-Checks.
///
/// # Description
/// Modelliert den Ausgang einer Prüfung mit einer menschenlesbaren Nachricht.
/// `Ok` steht für einen bestandenen Check, `Warn` für einen nicht-kritischen
/// Mangel und `Fail` für einen kritischen Fehler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// Check bestanden; die Nachricht beschreibt den positiven Befund.
    Ok(String),
    /// Nicht-kritischer Mangel; die Nachricht beschreibt die Einschränkung.
    Warn(String),
    /// Kritischer Fehler; die Nachricht beschreibt das Problem.
    Fail(String),
}

/// Ein benannter, read-only ausführbarer Diagnose-Check.
///
/// # Description
/// Implementierungen kapseln genau eine Prüfung. `id` liefert einen stabilen
/// Bezeichner (für Ausgabe/Filterung), `run` führt die Prüfung fehlertolerant
/// aus und liefert ein [`CheckOutcome`].
///
/// # Concurrency
/// Implementierungen müssen read-only und von mehreren Threads aus sicher
/// aufrufbar sein.
pub trait DoctorCheck {
    /// Liefert den stabilen Bezeichner dieses Checks.
    ///
    /// # Returns
    /// Ein `&str`, z. B. `"system/os"` oder `"sandbox/bwrap"`.
    fn id(&self) -> &str;

    /// Führt die Prüfung read-only aus.
    ///
    /// # Returns
    /// Ein [`CheckOutcome`] mit menschenlesbarer Begründung.
    ///
    /// # Concurrency
    /// Read-only; sicher aus mehreren Threads aufrufbar.
    fn run(&self) -> CheckOutcome;
}

/// Prüft das erkannte Betriebssystem via [`Platform::detect`].
///
/// # Description
/// Liefert für explizit unterstützte Systeme [`CheckOutcome::Ok`] mit dem
/// erkannten OS-Namen; ein [`Os::Other`] wird als [`CheckOutcome::Warn`]
/// gemeldet, da nicht explizit unterstützt.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCheck;

impl DoctorCheck for SystemCheck {
    /// Liefert den Bezeichner `"system/os"`.
    fn id(&self) -> &str {
        "system/os"
    }

    /// Erkennt das Betriebssystem und meldet dessen Namen.
    fn run(&self) -> CheckOutcome {
        let platform = Platform::detect();
        let name = os_name(platform.os);
        match platform.os {
            Os::Other => CheckOutcome::Warn(format!("nicht unterstütztes Betriebssystem: {name}")),
            _ => CheckOutcome::Ok(format!("Betriebssystem: {name}")),
        }
    }
}

/// Liefert einen menschenlesbaren OS-Namen.
fn os_name(os: Os) -> &'static str {
    match os {
        Os::Linux => "Linux",
        Os::MacOs => "macOS",
        Os::Windows => "Windows",
        Os::Other => "Other",
    }
}

/// Prüft, ob das Sandbox-Tool `bwrap` im `PATH` auffindbar ist.
///
/// # Description
/// Durchsucht die `PATH`-Umgebungsvariable nach einer ausführbaren `bwrap`-
/// Datei. Bei Fund [`CheckOutcome::Ok`], sonst [`CheckOutcome::Warn`]. Ohne
/// ein ausführbares `bwrap` ist Bubblewrap-Isolation nicht verfügbar.
#[derive(Debug, Clone, Copy, Default)]
pub struct SandboxCheck;

impl DoctorCheck for SandboxCheck {
    /// Liefert den Bezeichner `"sandbox/bwrap"`.
    fn id(&self) -> &str {
        "sandbox/bwrap"
    }

    /// Sucht `bwrap` im `PATH`.
    fn run(&self) -> CheckOutcome {
        match find_executable_in_path("bwrap") {
            Some(path) => CheckOutcome::Ok(format!("bwrap gefunden: {}", path.display())),
            None => CheckOutcome::Warn(
                "Bubblewrap-Isolation nicht verfügbar: bwrap ist nicht ausführbar im PATH"
                    .to_owned(),
            ),
        }
    }
}

/// File name of the job sandbox trampoline shipped next to `harw`
/// (`harw_job_runtime::host::TRAMPOLINE_NAME`).
pub const TRAMPOLINE_NAME: &str = "harw-job-exec";

/// Reports whether the `harw-job-exec` trampoline is installed (PL-97 E3).
///
/// # Description
/// The sandboxed job backends (Landlock trampoline, Bubblewrap ∘
/// trampoline) need `harw-job-exec`: at `[jobs] trampoline` when the trusted
/// config sets it, otherwise next to the running `harw`. Missing is a
/// [`CheckOutcome::Warn`] (jobs still run, but only with Bubblewrap alone
/// or without a sandbox backend). Off Linux (including Android) the
/// trampoline is not shipped and the check passes. Read-only: it loads the
/// config layers below `home` like [`PlaintextSecretRefCheck`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrampolineCheck {
    /// harw home whose trusted config layers may set `[jobs] trampoline`.
    home: PathBuf,
    /// Directory of the running `harw` (`None`: unknown).
    exe_dir: Option<PathBuf>,
}

impl TrampolineCheck {
    /// The check for `home` and the directory of the running executable.
    #[must_use]
    pub fn new(home: &Path) -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        Self::with_exe_dir(home, exe_dir)
    }

    /// The check with an explicit executable directory (tests, installers).
    #[must_use]
    pub fn with_exe_dir(home: &Path, exe_dir: Option<PathBuf>) -> Self {
        Self {
            home: home.to_path_buf(),
            exe_dir,
        }
    }
}

impl DoctorCheck for TrampolineCheck {
    /// Returns `"install/harw-job-exec"`.
    fn id(&self) -> &str {
        "install/harw-job-exec"
    }

    fn run(&self) -> CheckOutcome {
        if !cfg!(target_os = "linux") {
            return CheckOutcome::Ok(format!(
                "{TRAMPOLINE_NAME} wird auf diesem System nicht benötigt"
            ));
        }
        // Nur vertraute Layer: ein nicht vertrautes Projekt kann
        // `[jobs] trampoline` ohnehin nicht setzen (harw-config).
        let configured = harw_home::config_layers(&self.home)
            .ok()
            .and_then(|layers| harw_config::discover_config(&layers).ok())
            .and_then(|config| config.harness.jobs.trampoline);
        trampoline_outcome(configured.as_deref(), self.exe_dir.as_deref())
    }
}

/// The outcome of [`TrampolineCheck`] for a configured path or the
/// executable directory (pure apart from file metadata).
fn trampoline_outcome(configured: Option<&Path>, exe_dir: Option<&Path>) -> CheckOutcome {
    let (candidate, origin) = match (configured, exe_dir) {
        (Some(path), _) => (path.to_path_buf(), "[jobs] trampoline"),
        (None, Some(dir)) => (dir.join(TRAMPOLINE_NAME), "neben harw"),
        (None, None) => {
            return CheckOutcome::Warn(format!(
                "{TRAMPOLINE_NAME} nicht prüfbar: Verzeichnis des laufenden harw unbekannt"
            ));
        }
    };
    if candidate.is_absolute() && is_executable_file(&candidate) {
        CheckOutcome::Ok(format!(
            "{TRAMPOLINE_NAME} gefunden ({origin}): {}",
            candidate.display()
        ))
    } else {
        CheckOutcome::Warn(format!(
            "{TRAMPOLINE_NAME} fehlt ({origin}: {}): gesandboxte Jobs laufen ohne Landlock-\
             Trampolin (nur Bubblewrap oder ohne Sandbox). Neu installieren (`make install`, \
             `harw update` oder `scripts/install.sh --binary`) oder `[jobs] trampoline` setzen",
            candidate.display()
        ))
    }
}

/// One readiness stage of a [`harw_dod_client::ExecutionChainReport`] as a
/// doctor check (PL-97 E5).
///
/// # Description
/// The id is `chain/<stage>` (`installed`, `configured`, `running`,
/// `ready`). A stage without warnings or missing items is
/// [`CheckOutcome::Ok`]; otherwise [`CheckOutcome::Warn`] naming the
/// items. Never [`CheckOutcome::Fail`]: harw runs without the full chain
/// (weaker sandbox, no cgroup limits, no DoD), the report only says so
/// honestly. The report is collected by the caller (`harw doctor`); this
/// check is pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionChainCheck {
    id: String,
    stage: harw_dod_client::ChainStage,
    report: harw_dod_client::ExecutionChainReport,
}

impl ExecutionChainCheck {
    /// The check of `stage` in `report`.
    #[must_use]
    pub fn new(
        report: harw_dod_client::ExecutionChainReport,
        stage: harw_dod_client::ChainStage,
    ) -> Self {
        Self {
            id: format!("chain/{stage}"),
            stage,
            report,
        }
    }
}

impl DoctorCheck for ExecutionChainCheck {
    /// Returns `"chain/<stage>"`.
    fn id(&self) -> &str {
        &self.id
    }

    fn run(&self) -> CheckOutcome {
        use harw_dod_client::ChainLevel;
        let summary = self.report.stage_summary(self.stage);
        match self.report.stage_level(self.stage) {
            ChainLevel::Ok | ChainLevel::Skip => CheckOutcome::Ok(summary),
            ChainLevel::Warn | ChainLevel::Miss => CheckOutcome::Warn(summary),
        }
    }
}

/// One [`ExecutionChainCheck`] per readiness stage of `report`, in order.
#[must_use]
pub fn execution_chain_checks(
    report: &harw_dod_client::ExecutionChainReport,
) -> Vec<Box<dyn DoctorCheck>> {
    harw_dod_client::ChainStage::ALL
        .into_iter()
        .map(|stage| {
            Box::new(ExecutionChainCheck::new(report.clone(), stage)) as Box<dyn DoctorCheck>
        })
        .collect()
}

/// Sucht ein ausführbares Programm namens `bin` in den `PATH`-Einträgen.
///
/// Liefert den ersten ausführbaren Kandidatenpfad, sonst `None`. Fehlertolerant:
/// ein fehlendes `PATH` ergibt `None`. Unter Unix reicht eine vorhandene Datei
/// nicht aus; mindestens ein Execute-Bit muss gesetzt sein.
fn find_executable_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }

    #[cfg(not(unix))]
    {
        true
    }
}

/// Beobachtbare, von der vertrauenswürdigen Composition Root gelieferte
/// Evidenz über eine Tool-Komposition.
///
/// `harw-install` konstruiert keine Sessions und darf deshalb weder einen
/// `SpawnContext` noch einen Approval-Handler erraten. Die
/// aufrufende Composition Root kann nur Fakten einsetzen, die sie tatsächlich
/// beim Aufbau der Laufzeit beobachtet hat. Nicht gelieferte Fakten bleiben
/// explizit unbekannt.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeCompositionEvidence {
    /// Die Namen der Tools, die der Komposition tatsächlich angeboten werden.
    /// `None` bedeutet: Die Tool-Fläche wurde nicht konfiguriert oder nicht
    /// an die Diagnose übergeben.
    pub advertised_tools: Option<Vec<String>>,
    /// Ob dieselbe Composition Root einen vertrauenswürdigen `SpawnContext`
    /// an die Session gebunden hat.
    pub has_trusted_spawn_context: Option<bool>,
    /// Ob dieselbe Composition Root eine Approval-Grenze für mutierende oder
    /// Shell-Tools registriert hat.
    pub has_approval_boundary: Option<bool>,
}

impl RuntimeCompositionEvidence {
    /// Erzeugt Evidenz ohne konfigurierte Runtime-Composition.
    #[must_use]
    pub fn not_configured() -> Self {
        Self::default()
    }
}

/// Prüft, ob eine beobachtete Tool-Komposition für Shell- und Schreibtools an
/// die nötigen Laufzeitgrenzen gebunden ist.
///
/// Ohne vom Composition Root gelieferte Evidenz wird bewusst kein positiver
/// Sicherheitsbefund ausgegeben: `harw-install` kann dann nur
/// "unbekannt/nicht konfiguriert" melden.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RuntimeCompositionCheck {
    evidence: RuntimeCompositionEvidence,
}

impl RuntimeCompositionCheck {
    /// Erzeugt einen Check für die gelieferte Runtime-Composition-Evidenz.
    #[must_use]
    pub fn new(evidence: RuntimeCompositionEvidence) -> Self {
        Self { evidence }
    }
}

impl DoctorCheck for RuntimeCompositionCheck {
    fn id(&self) -> &str {
        "runtime/tool-boundaries"
    }

    fn run(&self) -> CheckOutcome {
        let Some(tools) = &self.evidence.advertised_tools else {
            return CheckOutcome::Warn(
                "Runtime-Tool-Komposition nicht konfiguriert: SpawnContext- und Approval-Grenze unbekannt"
                    .to_owned(),
            );
        };

        if !tools.iter().any(|tool| is_sensitive_tool(tool)) {
            return CheckOutcome::Ok(
                "keine Shell- oder Schreibtools in der beobachteten Tool-Komposition".to_owned(),
            );
        }

        match (
            self.evidence.has_trusted_spawn_context,
            self.evidence.has_approval_boundary,
        ) {
            (Some(false), _) => CheckOutcome::Fail(
                "Shell-/Schreibtools werden angeboten, aber kein vertrauenswürdiger SpawnContext ist gebunden"
                    .to_owned(),
            ),
            (_, Some(false)) => CheckOutcome::Fail(
                "Shell-/Schreibtools werden angeboten, aber keine Approval-Grenze ist gebunden"
                    .to_owned(),
            ),
            (Some(true), Some(true)) => CheckOutcome::Ok(
                "Shell-/Schreibtools sind an vertrauenswürdigen SpawnContext und Approval-Grenze gebunden"
                    .to_owned(),
            ),
            _ => CheckOutcome::Warn(
                "Shell-/Schreibtools werden angeboten, aber SpawnContext- oder Approval-Evidenz ist unbekannt/nicht konfiguriert"
                    .to_owned(),
            ),
        }
    }
}

fn is_sensitive_tool(tool: &str) -> bool {
    matches!(
        tool,
        "shell.exec" | "fs.write" | "fs.edit" | "filesystem.write"
    )
}

/// Prüft den erkannten Service-Manager via [`detect_service_manager`].
///
/// # Description
/// Meldet die Art des Service-Managers ([`ServiceKind`]). Ein
/// [`ServiceKind::Unsupported`] wird als [`CheckOutcome::Warn`] gemeldet, alle
/// konkreten Manager als [`CheckOutcome::Ok`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ServiceManagerCheck;

impl DoctorCheck for ServiceManagerCheck {
    /// Liefert den Bezeichner `"service/manager"`.
    fn id(&self) -> &str {
        "service/manager"
    }

    /// Erkennt den Service-Manager der aktuellen Plattform.
    fn run(&self) -> CheckOutcome {
        let platform = Platform::detect();
        let manager = detect_service_manager(&platform);
        match manager.kind() {
            ServiceKind::Systemd => CheckOutcome::Ok("Service-Manager: systemd".to_owned()),
            ServiceKind::Launchd => CheckOutcome::Ok("Service-Manager: launchd".to_owned()),
            ServiceKind::Schtasks => CheckOutcome::Ok("Service-Manager: schtasks".to_owned()),
            ServiceKind::Unsupported => {
                CheckOutcome::Warn("kein unterstützter Service-Manager verfügbar".to_owned())
            }
        }
    }
}

/// Prüft die Existenz des harw-Home-Verzeichnisses.
///
/// # Description
/// Meldet [`CheckOutcome::Ok`], wenn das Verzeichnis existiert, sonst
/// [`CheckOutcome::Fail`], da nachgelagerte Checks darauf aufbauen.
#[derive(Debug, Clone)]
pub struct HomeExistsCheck {
    /// Pfad zum harw-Home-Verzeichnis (`~/.harw`).
    home: PathBuf,
}

impl HomeExistsCheck {
    /// Erzeugt einen [`HomeExistsCheck`] für das gegebene Home-Verzeichnis.
    ///
    /// # Arguments
    /// - `home` (`&Path`): Pfad zum harw-Home-Verzeichnis; wird kopiert.
    ///
    /// # Returns
    /// Einen neuen [`HomeExistsCheck`].
    pub fn new(home: &Path) -> Self {
        HomeExistsCheck {
            home: home.to_path_buf(),
        }
    }
}

impl DoctorCheck for HomeExistsCheck {
    /// Liefert den Bezeichner `"home/exists"`.
    fn id(&self) -> &str {
        "home/exists"
    }

    /// Prüft, ob das Home-Verzeichnis als Verzeichnis existiert.
    fn run(&self) -> CheckOutcome {
        if self.home.is_dir() {
            CheckOutcome::Ok(format!(
                "Home-Verzeichnis vorhanden: {}",
                self.home.display()
            ))
        } else {
            CheckOutcome::Fail(format!("Home-Verzeichnis fehlt: {}", self.home.display()))
        }
    }
}

/// Prüft die Berechtigungen des harw-Home-Verzeichnisses.
///
/// # Description
/// Verlangt unter Unix den Modus `0700` (nur Eigentümer). Abweichende Modi
/// werden als [`CheckOutcome::Warn`] gemeldet. Existiert das Verzeichnis nicht,
/// resultiert ein [`CheckOutcome::Warn`]. Auf Nicht-Unix-Systemen kann der Modus
/// nicht geprüft werden und der Check meldet [`CheckOutcome::Ok`] als „nicht
/// anwendbar".
#[derive(Debug, Clone)]
pub struct HomePermsCheck {
    /// Pfad zum harw-Home-Verzeichnis (`~/.harw`).
    home: PathBuf,
}

impl HomePermsCheck {
    /// Erzeugt einen [`HomePermsCheck`] für das gegebene Home-Verzeichnis.
    ///
    /// # Arguments
    /// - `home` (`&Path`): Pfad zum harw-Home-Verzeichnis; wird kopiert.
    ///
    /// # Returns
    /// Einen neuen [`HomePermsCheck`].
    pub fn new(home: &Path) -> Self {
        HomePermsCheck {
            home: home.to_path_buf(),
        }
    }
}

impl DoctorCheck for HomePermsCheck {
    /// Liefert den Bezeichner `"home/perms"`.
    fn id(&self) -> &str {
        "home/perms"
    }

    /// Prüft unter Unix den Modus `0700` des Home-Verzeichnisses.
    fn run(&self) -> CheckOutcome {
        if !self.home.exists() {
            return CheckOutcome::Warn(format!(
                "Home-Verzeichnis fehlt, Berechtigungen nicht prüfbar: {}",
                self.home.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::metadata(&self.home) {
                Ok(meta) => {
                    let mode = meta.permissions().mode() & 0o777;
                    if mode == 0o700 {
                        CheckOutcome::Ok(format!(
                            "Home-Berechtigungen korrekt (0700): {}",
                            self.home.display()
                        ))
                    } else {
                        CheckOutcome::Warn(format!(
                            "Home-Berechtigungen {mode:04o}, erwartet 0700: {}",
                            self.home.display()
                        ))
                    }
                }
                Err(err) => CheckOutcome::Warn(format!(
                    "Home-Metadaten nicht lesbar ({err}): {}",
                    self.home.display()
                )),
            }
        }
        #[cfg(not(unix))]
        {
            CheckOutcome::Ok(format!(
                "Berechtigungsprüfung auf dieser Plattform nicht anwendbar: {}",
                self.home.display()
            ))
        }
    }
}

/// Höchstzahl der Ordner, die [`SharedWritableFoldersCheck`] einzeln nennt.
const MAX_LISTED_SHARED_FOLDERS: usize = 20;

/// Sucht für alle beschreibbare Ordner im harw-Home.
///
/// # Description
/// In einem Ordner mit `o+w` ohne Sticky-Bit aktualisiert harw keine Dateien.
/// Solche Ordner werden als [`CheckOutcome::Warn`] mit der Abhilfe je Ordner
/// gemeldet, nie als [`CheckOutcome::Fail`]. Eine unvollständige Suche ist
/// ebenfalls [`CheckOutcome::Warn`]. Read-only und begrenzt; Links im Home wird
/// nicht gefolgt.
#[derive(Debug, Clone)]
pub struct SharedWritableFoldersCheck {
    /// Pfad zum harw-Home-Verzeichnis (`~/.harw`).
    home: PathBuf,
}

impl SharedWritableFoldersCheck {
    /// Erzeugt einen [`SharedWritableFoldersCheck`] für das gegebene
    /// Home-Verzeichnis.
    ///
    /// # Arguments
    /// - `home` (`&Path`): Pfad zum harw-Home-Verzeichnis; wird kopiert.
    ///
    /// # Returns
    /// Einen neuen [`SharedWritableFoldersCheck`].
    pub fn new(home: &Path) -> Self {
        SharedWritableFoldersCheck {
            home: home.to_path_buf(),
        }
    }
}

impl DoctorCheck for SharedWritableFoldersCheck {
    /// Liefert den Bezeichner `"home/shared-writable"`.
    fn id(&self) -> &str {
        "home/shared-writable"
    }

    /// Listet die betroffenen Ordner, ohne etwas zu ändern.
    fn run(&self) -> CheckOutcome {
        if !self.home.exists() {
            return CheckOutcome::Warn(format!(
                "Home-Verzeichnis fehlt, Ordner nicht prüfbar: {:?}",
                self.home
            ));
        }
        match shared_writable_folders(&self.home) {
            Ok(found) => shared_writable_outcome(&self.home, &found),
            // Der Fehlertext enthält den rohen Pfad; die Meldung bleibt einzeilig.
            Err(error) => CheckOutcome::Warn(format!(
                "Ordner im harw-Home nicht prüfbar: {}",
                error.to_string().replace(char::is_control, " ")
            )),
        }
    }
}

/// Übersetzt das Suchergebnis in ein einzeiliges [`CheckOutcome`].
fn shared_writable_outcome(home: &Path, found: &SharedWritableFolders) -> CheckOutcome {
    let count = found.folders.len();
    if count == 0 {
        return if found.complete {
            CheckOutcome::Ok(format!(
                "keine für alle beschreibbaren Ordner im harw-Home: {home:?}"
            ))
        } else {
            CheckOutcome::Warn(format!(
                "Ordner im harw-Home nicht vollständig geprüft, bisher keine für alle \
                 beschreibbaren gefunden: {home:?}"
            ))
        };
    }
    let mut remedies = found
        .folders
        .iter()
        .take(MAX_LISTED_SHARED_FOLDERS)
        .map(|folder| shared_writable_remedy(folder))
        .collect::<Vec<_>>()
        .join("; ");
    if count > MAX_LISTED_SHARED_FOLDERS {
        remedies.push_str(&format!(
            " und {} weitere",
            count - MAX_LISTED_SHARED_FOLDERS
        ));
    }
    let incomplete = if found.complete {
        ""
    } else {
        " (Prüfung nicht vollständig, die Anzahl ist ein Mindestwert)"
    };
    CheckOutcome::Warn(format!(
        "{count} für alle beschreibbare(r) Ordner im harw-Home{incomplete}; harw aktualisiert \
         dort keine Dateien. Abhilfe: {remedies}"
    ))
}

/// Vorberechnete Evidenz der Audit-Integritätsprüfung
/// (`docs/design/secrets-and-audit.md` §4.3): Hash-Kette (`audit.log`) und
/// signierte ML-DSA-Checkpoints (`checkpoints.log`) eines konfigurierten
/// Geheimnisspeichers.
///
/// `harw-install` hängt bewusst nicht von `harw-secrets` ab (Layering
/// zwischen Installations-Diagnose und der Krypto-/Audit-Implementierung).
/// Deshalb kann [`AuditIntegrityCheck`] die Prüfung nicht selbst ausführen —
/// der Aufrufer (`harw-cli`s `doctor`-Befehl) ruft die tatsächliche
/// Verifikation über `harw_secrets::SecretStore::verify_persisted_audit_chain`
/// und `harw_secrets::SecretStore::verify_persisted_checkpoints` auf und
/// liefert nur das fertige Ergebnis hierher — exakt dasselbe Muster wie
/// [`RuntimeCompositionCheck`] für die Tool-Komposition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditIntegrityEvidence {
    /// Weder Audit-Log noch Checkpoint-Datei enthalten etwas (Datei fehlt
    /// oder ist leer): kein Fund, kein Bruch — ein Speicher, der noch nie
    /// durabel mutiert oder einen Checkpoint signiert hat, sieht genauso aus.
    Absent,
    /// Hash-Kette und Checkpoints wurden gelesen und vollständig verifiziert
    /// (innere Verkettung, Monotonie, Reichweite; Signaturen nur, wenn ein
    /// Verifikationsschlüssel konfiguriert war).
    Intact {
        /// Anzahl der Ereignisse in der Audit-Kette.
        event_count: u64,
        /// Anzahl der Checkpoints in der Checkpoint-Datei.
        checkpoint_count: u64,
        /// Ob ML-DSA-Signaturen tatsächlich geprüft wurden.
        signatures_checked: bool,
    },
    /// Eine der beiden Dateien konnte nicht gelesen/dekodiert werden — weder
    /// „unversehrt" noch „Bruch" feststellbar.
    Unreadable(String),
    /// Ein tatsächlicher Bruch wurde festgestellt (Hash-Kette, Checkpoint-
    /// Verkettung, Monotonie, Reichweite oder Signatur).
    Broken(String),
}

/// Prüft die Audit-Integrität (§4.3) anhand vorberechneter
/// [`AuditIntegrityEvidence`].
///
/// # Description
/// Übersetzt die vier Evidenzfälle in ein [`CheckOutcome`]: `Absent` und
/// `Intact` sind bestanden, `Unreadable` ist ein nicht-kritischer Mangel
/// (wir konnten nicht nachsehen), `Broken` ist das Sicherheitsereignis
/// dieses Checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditIntegrityCheck {
    evidence: AuditIntegrityEvidence,
}

impl AuditIntegrityCheck {
    /// Erzeugt den Check für die gelieferte Evidenz.
    #[must_use]
    pub fn new(evidence: AuditIntegrityEvidence) -> Self {
        Self { evidence }
    }
}

impl DoctorCheck for AuditIntegrityCheck {
    /// Liefert den Bezeichner `"secrets/audit-integrity"`.
    fn id(&self) -> &str {
        "secrets/audit-integrity"
    }

    /// Übersetzt die Evidenz in ein [`CheckOutcome`].
    fn run(&self) -> CheckOutcome {
        match &self.evidence {
            AuditIntegrityEvidence::Absent => CheckOutcome::Ok(
                "keine Audit-Historie vorhanden (noch nie durabel mutiert oder Checkpoint signiert)"
                    .to_owned(),
            ),
            AuditIntegrityEvidence::Intact {
                event_count,
                checkpoint_count,
                signatures_checked,
            } => {
                let signature_note = if *signatures_checked {
                    "Signaturen geprüft"
                } else {
                    "Signaturen nicht geprüft (kein Verifikationsschlüssel konfiguriert)"
                };
                CheckOutcome::Ok(format!(
                    "Audit-Kette unversehrt ({event_count} Ereignisse), {checkpoint_count} Checkpoints unversehrt ({signature_note})"
                ))
            }
            AuditIntegrityEvidence::Unreadable(reason) => {
                CheckOutcome::Warn(format!("Audit-Integrität nicht prüfbar: {reason}"))
            }
            AuditIntegrityEvidence::Broken(reason) => {
                CheckOutcome::Fail(format!("Audit-Integrität verletzt: {reason}"))
            }
        }
    }
}

/// Vorberechnete Evidenz der KEK-Schlüsseldatei-Berechtigungsprüfung.
///
/// `harw-install` hängt aus denselben Layering-Gründen wie
/// [`AuditIntegrityEvidence`] nicht von `harw-secrets` ab; der Aufrufer
/// liefert das Ergebnis von `harw_secrets::kek::check_key_file_permissions`
/// hierher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KekFilePermsEvidence {
    /// Kein dateibasierter KEK konfiguriert (kein KEK oder Keyring-/EnvSeed-
    /// Provenienz): diese Prüfung ist nicht anwendbar.
    NotApplicable,
    /// Die Schlüsseldatei unter `path` hat sichere Berechtigungen (`0600`).
    Ok {
        /// Pfad der geprüften Schlüsseldatei.
        path: String,
    },
    /// Die Schlüsseldatei unter `path` hat unsichere Berechtigungen oder ist
    /// anderweitig nicht ladbar; `reason` beschreibt das Problem ohne
    /// Schlüsselinhalt.
    Unsafe {
        /// Pfad der geprüften Schlüsseldatei.
        path: String,
        /// Menschenlesbare Fehlerbeschreibung ohne Schlüsselinhalt.
        reason: String,
    },
}

/// Prüft, dass die konfigurierte KEK-Schlüsseldatei — falls vorhanden — nur
/// vom Eigentümer lesbar ist (`0600`), anhand vorberechneter
/// [`KekFilePermsEvidence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KekFilePermsCheck {
    evidence: KekFilePermsEvidence,
}

impl KekFilePermsCheck {
    /// Erzeugt den Check für die gelieferte Evidenz.
    #[must_use]
    pub fn new(evidence: KekFilePermsEvidence) -> Self {
        Self { evidence }
    }
}

impl DoctorCheck for KekFilePermsCheck {
    /// Liefert den Bezeichner `"secrets/kek-file-perms"`.
    fn id(&self) -> &str {
        "secrets/kek-file-perms"
    }

    /// Übersetzt die Evidenz in ein [`CheckOutcome`].
    fn run(&self) -> CheckOutcome {
        match &self.evidence {
            KekFilePermsEvidence::NotApplicable => CheckOutcome::Ok(
                "kein dateibasierter KEK konfiguriert — Berechtigungsprüfung nicht anwendbar"
                    .to_owned(),
            ),
            KekFilePermsEvidence::Ok { path } => CheckOutcome::Ok(format!(
                "KEK-Schlüsseldatei-Berechtigungen sicher (0600): {path}"
            )),
            KekFilePermsEvidence::Unsafe { path, reason } => CheckOutcome::Fail(format!(
                "KEK-Schlüsseldatei '{path}' hat unsichere Berechtigungen: {reason}"
            )),
        }
    }
}

/// Warnt vor Klartext-Secret-Referenzen (`env:`, `file:`, `file-json:`) im
/// aufgelösten Config-Universum eines harw-Home-Verzeichnisses.
///
/// # Description
/// Lädt dieselben Config-Layer wie der `harw doctor`-Befehl
/// (`harw_home::config_layers`) und wertet sie mit
/// `harw_config::discover_config` aus. Danach zählt [`plaintext_secret_refs`]
/// jede Referenz auf, die noch nicht durch den `harw-secrets`-SecretStore
/// (`keyring:`/`secrets:`) abgesichert ist. Funktionieren tut so eine
/// Referenz weiterhin — der Check meldet nur den unverschlüsselten Zustand
/// und verweist auf `harw auth migrate`.
///
/// Ist die Konfiguration nicht ladbar, wird ebenfalls [`CheckOutcome::Warn`]
/// gemeldet, aber ohne die Fehlermeldung selbst: der Check bleibt bewusst
/// inhaltsfrei, Details nennt die Konfigurationsprüfung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaintextSecretRefCheck {
    /// Pfad zum harw-Home-Verzeichnis (`~/.harw`).
    home: PathBuf,
}

impl PlaintextSecretRefCheck {
    /// Erzeugt einen [`PlaintextSecretRefCheck`] für das gegebene Home-Verzeichnis.
    ///
    /// # Arguments
    /// - `home` (`&Path`): Pfad zum harw-Home-Verzeichnis; wird kopiert.
    ///
    /// # Returns
    /// Einen neuen [`PlaintextSecretRefCheck`].
    #[must_use]
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
        }
    }
}

impl DoctorCheck for PlaintextSecretRefCheck {
    /// Liefert den Bezeichner `"secrets/plaintext-refs"`.
    fn id(&self) -> &str {
        "secrets/plaintext-refs"
    }

    /// Lädt die Config-Layer und meldet gefundene Klartext-Secret-Referenzen.
    fn run(&self) -> CheckOutcome {
        match harw_home::config_layers(&self.home) {
            Ok(layers) => plaintext_refs_outcome_for_layers(&layers),
            Err(err) => CheckOutcome::Warn(format!(
                "Config-Layer nicht ermittelbar; Klartext-Secret-Referenzen nicht prüfbar ({err}): {}",
                self.home.display()
            )),
        }
    }
}

/// Lädt die Konfiguration aus `layers` und übersetzt gefundene
/// Klartext-Secret-Referenzen in ein [`CheckOutcome`].
///
/// Gibt bei einem Ladefehler bewusst nicht die `ConfigError`-Nachricht aus: der
/// Check bleibt inhaltsfrei, Details nennt die Konfigurationsprüfung.
fn plaintext_refs_outcome_for_layers(layers: &[PathBuf]) -> CheckOutcome {
    match harw_config::discover_config(layers) {
        Ok(config) => plaintext_refs_outcome(&plaintext_secret_refs(&config)),
        Err(_) => CheckOutcome::Warn(
            "Konfiguration nicht ladbar; Klartext-Secret-Referenzen nicht prüfbar (Details: `harw doctor`-Konfigurationsprüfung)"
                .to_owned(),
        ),
    }
}

/// Prüft, ob eine [`SecretRef`] auf Klartext verweist (`env:`/`file:`/
/// `file-json:`) statt auf einen abgesicherten Speicher (`keyring:`/
/// `secrets:`).
///
/// Exhaustives Match ohne Wildcard: eine neue `SecretRef`-Variante zwingt
/// hier zu einer expliziten Entscheidung.
fn is_plaintext(r: &SecretRef) -> bool {
    match r {
        SecretRef::Env(_) | SecretRef::File(_) | SecretRef::FileJson { .. } => true,
        SecretRef::Keyring(_) | SecretRef::Secrets(_) => false,
    }
}

/// Zählt alle Klartext-Secret-Referenzen (`env:`, `file:`, `file-json:`) im
/// aufgelösten Config-Universum auf.
///
/// # Description
/// Durchsucht Provider-Auth, sensible Provider-Header, MCP-Server-Auth,
/// Telegram-Channel-Tokens, `auth.toml`-Credentials (einzeln und im
/// Credential-Pool) sowie die Principals des MCP-Listeners. Nur
/// [`SecretRef::as_ref_string`] wird verwendet, niemals ein aufgelöster Wert.
///
/// # Returns
/// Eine `Vec<String>` mit je einer Zeile `<ort>=<referenz>`, sortiert und
/// dedupliziert — deterministisch trotz der `HashMap`-Iterationsreihenfolge
/// im Config-Universum.
#[must_use]
pub fn plaintext_secret_refs(config: &ResolvedConfig) -> Vec<String> {
    let mut found = Vec::new();

    for (key, provider) in &config.providers {
        if let Some(auth) = &provider.auth
            && is_plaintext(auth)
        {
            found.push(format!("providers.{key}.auth={}", auth.as_ref_string()));
        }
        for (name, value) in &provider.headers {
            if !ProviderToml::is_sensitive_header_name(name) {
                continue;
            }
            // Ein Header, der nicht als SecretRef parsbar ist, kann selbst
            // ein literaler Klartextwert sein — der wird hier niemals
            // ausgegeben.
            let Ok(r) = value.parse::<SecretRef>() else {
                continue;
            };
            if is_plaintext(&r) {
                found.push(format!(
                    "providers.{key}.headers.{name}={}",
                    r.as_ref_string()
                ));
            }
        }
    }

    for (key, mcp) in &config.mcps {
        if let Some(auth) = &mcp.auth
            && is_plaintext(auth)
        {
            found.push(format!("mcps.{key}.auth={}", auth.as_ref_string()));
        }
    }

    for (key, channel) in &config.channels {
        match channel {
            harw_config::ChannelToml::Telegram(t) => {
                if is_plaintext(&t.bot_token_ref) {
                    found.push(format!(
                        "channels.{key}.bot_token_ref={}",
                        t.bot_token_ref.as_ref_string()
                    ));
                }
                if let Some(webhook) = &t.transport_webhook
                    && is_plaintext(&webhook.secret_token_ref)
                {
                    found.push(format!(
                        "channels.{key}.transport_webhook.secret_token_ref={}",
                        webhook.secret_token_ref.as_ref_string()
                    ));
                }
            }
        }
    }

    for (name, secret) in &config.auth.credentials {
        if is_plaintext(secret) {
            found.push(format!(
                "auth.credentials.{name}={}",
                secret.as_ref_string()
            ));
        }
    }

    for (pool, entries) in &config.auth.credential_pool {
        for (index, entry) in entries.iter().enumerate() {
            if is_plaintext(&entry.secret) {
                found.push(format!(
                    "auth.credential_pool.{pool}[{index}].secret={}",
                    entry.secret.as_ref_string()
                ));
            }
        }
    }

    for principal in &config.harness.mcp_listener.principals {
        if is_plaintext(&principal.credential_ref) {
            found.push(format!(
                "harness.mcp_listener.principals.{}.credential_ref={}",
                principal.id,
                principal.credential_ref.as_ref_string()
            ));
        }
    }

    found.sort();
    found.dedup();
    found
}

/// Übersetzt eine Liste gefundener Klartext-Secret-Referenzen in ein
/// [`CheckOutcome`].
///
/// Meldet bewusst nie [`CheckOutcome::Fail`]: eine Klartext-Referenz
/// funktioniert weiter, sie liegt nur unverschlüsselt vor.
fn plaintext_refs_outcome(found: &[String]) -> CheckOutcome {
    if found.is_empty() {
        return CheckOutcome::Ok(
            "keine Klartext-Secret-Referenzen (file:, file-json:, env:) konfiguriert".to_owned(),
        );
    }
    let n = found.len();
    let list = found.join(", ");
    CheckOutcome::Warn(format!(
        "{n} Klartext-Secret-Referenz(en) — funktionieren weiter, liegen aber unverschlüsselt vor; mit `harw auth migrate` in den verschlüsselten SecretStore überführen: {list}"
    ))
}

/// Baut die Standard-Check-Liste für die harw-Diagnose.
///
/// # Description
/// Stellt die Reihenfolge System → Sandbox → Runtime-Tool-Grenzen →
/// Service-Manager → Home-Existenz → Home-Berechtigungen → für alle
/// beschreibbare Ordner → Klartext-Secret-Referenzen zusammen. Die
/// Default-Composition übergibt keine Runtime-Evidenz; der Tool-Grenzen-Check
/// meldet deshalb ausdrücklich "unbekannt/nicht konfiguriert".
///
/// # Arguments
/// - `home` (`&Path`): Pfad zum harw-Home-Verzeichnis (`~/.harw`).
///
/// # Returns
/// Ein `Vec<Box<dyn DoctorCheck>>` mit den Standard-Checks.
///
/// # Concurrency
/// Reine Konstruktion; keine I/O, keine Locks.
///
/// # Examples
/// ```rust,no_run
/// use std::path::Path;
/// use harw_install::doctor::default_checks;
///
/// let checks = default_checks(Path::new("/home/u/.harw"));
/// assert_eq!(checks.len(), 9);
/// ```
pub fn default_checks(home: &Path) -> Vec<Box<dyn DoctorCheck>> {
    vec![
        Box::new(SystemCheck),
        Box::new(SandboxCheck),
        Box::new(TrampolineCheck::new(home)),
        Box::new(RuntimeCompositionCheck::new(
            RuntimeCompositionEvidence::not_configured(),
        )),
        Box::new(ServiceManagerCheck),
        Box::new(HomeExistsCheck::new(home)),
        Box::new(HomePermsCheck::new(home)),
        Box::new(SharedWritableFoldersCheck::new(home)),
        Box::new(PlaintextSecretRefCheck::new(home)),
    ]
}

/// Führt alle übergebenen Checks aus und sammelt deren Ergebnisse.
///
/// # Description
/// Ruft für jeden Check `run()` auf und paart das Ergebnis mit dessen `id()`.
/// Die Reihenfolge der Eingabe bleibt erhalten.
///
/// # Arguments
/// - `checks` (`&[Box<dyn DoctorCheck>]`): auszuführende Checks (geliehen).
///
/// # Returns
/// Ein `Vec<(String, CheckOutcome)>` mit je einem Eintrag pro Check.
///
/// # Concurrency
/// Führt die Checks sequenziell im aufrufenden Thread aus; read-only.
///
/// # Examples
/// ```rust,no_run
/// use std::path::Path;
/// use harw_install::doctor::{default_checks, run_all};
///
/// let checks = default_checks(Path::new("/home/u/.harw"));
/// let results = run_all(&checks);
/// assert_eq!(results.len(), 9);
/// ```
pub fn run_all(checks: &[Box<dyn DoctorCheck>]) -> Vec<(String, CheckOutcome)> {
    checks
        .iter()
        .map(|check| (check.id().to_owned(), check.run()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Ein Test-Check, der ein festes Ergebnis liefert.
    struct FixedCheck {
        id: &'static str,
        outcome: CheckOutcome,
    }

    impl DoctorCheck for FixedCheck {
        fn id(&self) -> &str {
            self.id
        }

        fn run(&self) -> CheckOutcome {
            self.outcome.clone()
        }
    }

    #[test]
    fn test_check_outcome_variants_distinct() {
        let ok = CheckOutcome::Ok("a".to_owned());
        let warn = CheckOutcome::Warn("a".to_owned());
        let fail = CheckOutcome::Fail("a".to_owned());
        assert_ne!(ok, warn);
        assert_ne!(warn, fail);
        assert_ne!(ok, fail);
    }

    #[test]
    fn test_check_outcome_matches_pattern() -> TestResult {
        let outcome = CheckOutcome::Warn("x".to_owned());
        match outcome {
            CheckOutcome::Warn(msg) => assert_eq!(msg, "x"),
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartete Warn, erhielt {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_run_all_length_matches_input() {
        let checks: Vec<Box<dyn DoctorCheck>> = vec![
            Box::new(FixedCheck {
                id: "a",
                outcome: CheckOutcome::Ok("ok".to_owned()),
            }),
            Box::new(FixedCheck {
                id: "b",
                outcome: CheckOutcome::Fail("bad".to_owned()),
            }),
        ];
        let results = run_all(&checks);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "a");
        assert_eq!(results[0].1, CheckOutcome::Ok("ok".to_owned()));
        assert_eq!(results[1].0, "b");
    }

    #[test]
    fn test_run_all_empty_is_empty() {
        let checks: Vec<Box<dyn DoctorCheck>> = Vec::new();
        assert!(run_all(&checks).is_empty());
    }

    #[test]
    fn test_default_checks_len_is_nine() -> TestResult {
        let checks = default_checks(Path::new("/tmp/harw-doctor-test"));
        assert_eq!(checks.len(), 9);
        checks
            .iter()
            .find(|check| check.id() == "home/shared-writable")
            .ok_or(TestError::Missing("shared writable folders check"))?;
        checks
            .iter()
            .find(|check| check.id() == "install/harw-job-exec")
            .ok_or(TestError::Missing("trampoline check"))?;
        checks
            .iter()
            .find(|check| check.id() == "secrets/plaintext-refs")
            .ok_or(TestError::Missing("plaintext secret ref check"))?;
        Ok(())
    }

    #[test]
    fn default_checks_report_missing_runtime_evidence_as_unknown() -> TestResult {
        let checks = default_checks(Path::new("/tmp/harw-doctor-test"));
        let check = checks
            .iter()
            .find(|check| check.id() == "runtime/tool-boundaries")
            .ok_or(TestError::Missing("runtime boundary check"))?;
        let result = check.run();

        assert!(
            matches!(result, CheckOutcome::Warn(message) if message.contains("nicht konfiguriert"))
        );
        Ok(())
    }

    #[test]
    fn doctor_reports_a_missing_trampoline_and_finds_an_installed_one() -> TestResult {
        let dir = temp_dir("trampoline")?;
        // Fehlt neben harw: Warnung mit Pfad und Abhilfe.
        let missing = trampoline_outcome(None, Some(&dir));
        assert!(
            matches!(&missing, CheckOutcome::Warn(message)
                if message.contains("harw-job-exec fehlt") && message.contains("[jobs] trampoline")),
            "{missing:?}"
        );
        // Nicht ausführbar zählt als fehlend.
        let binary = dir.join(TRAMPOLINE_NAME);
        std::fs::write(&binary, "#!/bin/sh\n").map_err(ctx("trampoline schreiben"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644))
                .map_err(ctx("0644"))?;
            assert!(matches!(
                trampoline_outcome(None, Some(&dir)),
                CheckOutcome::Warn(_)
            ));
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                .map_err(ctx("0755"))?;
        }
        let found = trampoline_outcome(None, Some(&dir));
        assert!(
            matches!(&found, CheckOutcome::Ok(message) if message.contains("neben harw")),
            "{found:?}"
        );
        // `[jobs] trampoline` geht vor; ein fehlender konfigurierter Pfad warnt.
        let configured = dir.join("elsewhere").join(TRAMPOLINE_NAME);
        let outcome = trampoline_outcome(Some(&configured), Some(&dir));
        assert!(
            matches!(&outcome, CheckOutcome::Warn(message) if message.contains("[jobs] trampoline")),
            "{outcome:?}"
        );
        let outcome = trampoline_outcome(Some(&binary), None);
        assert!(matches!(outcome, CheckOutcome::Ok(_)), "{outcome:?}");
        assert!(matches!(
            trampoline_outcome(None, None),
            CheckOutcome::Warn(_)
        ));
        assert_eq!(
            TrampolineCheck::with_exe_dir(&dir, None).id(),
            "install/harw-job-exec"
        );
        std::fs::remove_dir_all(&dir).map_err(ctx("aufräumen"))?;
        Ok(())
    }

    #[test]
    fn execution_chain_checks_report_one_stage_each_and_never_fail() {
        use harw_dod_client::{
            ChainBinary, ChainHost, ChainInputs, ExecutionChainReport, ServeWorkspace,
        };
        let report = ExecutionChainReport::build(&ChainInputs {
            binaries: vec![ChainBinary {
                name: "harw".to_owned(),
                found: Ok(PathBuf::from("/usr/local/bin/harw")),
                required: true,
            }],
            config: Ok(()),
            root: Err("cgroup root 'x' from config is not an absolute path".to_owned()),
            host: ChainHost {
                target_os: "linux".to_owned(),
                bwrap: Err("no trusted bwrap".to_owned()),
                trampoline: Ok(PathBuf::from("/usr/local/bin/harw-job-exec")),
                landlock_abi: Some(6),
            },
            serve: None,
            dod: None,
            serve_workspace: ServeWorkspace::default(),
        });
        let results = run_all(&execution_chain_checks(&report));
        let ids: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "chain/installed",
                "chain/configured",
                "chain/running",
                "chain/ready"
            ]
        );
        assert!(matches!(&results[0].1, CheckOutcome::Ok(_)), "{results:?}");
        assert!(
            matches!(&results[1].1, CheckOutcome::Warn(message)
                if message.contains("cgroup-root miss") && message.contains("not an absolute path")),
            "{results:?}"
        );
        assert!(matches!(&results[2].1, CheckOutcome::Ok(_)), "{results:?}");
        assert!(
            matches!(&results[3].1, CheckOutcome::Warn(message) if message.contains("bwrap warn")),
            "{results:?}"
        );
    }

    #[test]
    fn test_system_check_id_stable() {
        assert_eq!(SystemCheck.id(), "system/os");
    }

    #[test]
    fn test_home_exists_check_missing_fails() -> TestResult {
        let check = HomeExistsCheck::new(Path::new("/nonexistent/harw/home/xyz"));
        match check.run() {
            CheckOutcome::Fail(_) => {}
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartete Fail, erhielt {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn runtime_composition_without_evidence_is_explicitly_unknown() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence::not_configured());

        assert_eq!(
            check.run(),
            CheckOutcome::Warn(
                "Runtime-Tool-Komposition nicht konfiguriert: SpawnContext- und Approval-Grenze unbekannt"
                    .to_owned(),
            )
        );
    }

    #[test]
    fn runtime_composition_fails_when_sensitive_tools_lack_spawn_context() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence {
            advertised_tools: Some(vec!["fs.read".to_owned(), "shell.exec".to_owned()]),
            has_trusted_spawn_context: Some(false),
            has_approval_boundary: Some(true),
        });

        assert!(
            matches!(check.run(), CheckOutcome::Fail(message) if message.contains("SpawnContext"))
        );
    }

    #[test]
    fn runtime_composition_fails_when_sensitive_tools_lack_approval_boundary() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence {
            advertised_tools: Some(vec!["fs.write".to_owned()]),
            has_trusted_spawn_context: Some(true),
            has_approval_boundary: Some(false),
        });

        assert!(
            matches!(check.run(), CheckOutcome::Fail(message) if message.contains("Approval-Grenze"))
        );
    }

    #[test]
    fn runtime_composition_warns_when_sensitive_tool_boundary_evidence_is_partial() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence {
            advertised_tools: Some(vec!["filesystem.write".to_owned()]),
            has_trusted_spawn_context: Some(true),
            has_approval_boundary: None,
        });

        assert!(
            matches!(check.run(), CheckOutcome::Warn(message) if message.contains("unbekannt/nicht konfiguriert"))
        );
    }

    #[test]
    fn runtime_composition_accepts_observed_sensitive_tool_boundaries() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence {
            advertised_tools: Some(vec!["shell.exec".to_owned(), "fs.write".to_owned()]),
            has_trusted_spawn_context: Some(true),
            has_approval_boundary: Some(true),
        });

        assert!(matches!(check.run(), CheckOutcome::Ok(message) if message.contains("gebunden")));
    }

    #[test]
    fn runtime_composition_allows_a_tool_surface_without_sensitive_tools() {
        let check = RuntimeCompositionCheck::new(RuntimeCompositionEvidence {
            advertised_tools: Some(vec!["fs.read".to_owned(), "fs.search".to_owned()]),
            has_trusted_spawn_context: None,
            has_approval_boundary: None,
        });

        assert!(
            matches!(check.run(), CheckOutcome::Ok(message) if message.contains("keine Shell- oder Schreibtools"))
        );
    }

    #[test]
    fn sensitive_tool_detection_covers_supported_shell_and_write_names() {
        for tool in ["shell.exec", "fs.write", "filesystem.write"] {
            assert!(
                is_sensitive_tool(tool),
                "{tool} must require runtime guards"
            );
        }
        assert!(!is_sensitive_tool("fs.read"));
    }

    #[test]
    fn audit_integrity_check_id_stable() {
        assert_eq!(
            AuditIntegrityCheck::new(AuditIntegrityEvidence::Absent).id(),
            "secrets/audit-integrity"
        );
    }

    #[test]
    fn audit_integrity_absent_is_a_pass_with_a_note() {
        let check = AuditIntegrityCheck::new(AuditIntegrityEvidence::Absent);
        assert!(
            matches!(check.run(), CheckOutcome::Ok(message) if message.contains("keine Audit-Historie"))
        );
    }

    #[test]
    fn audit_integrity_intact_reports_counts_and_signature_status() {
        let check = AuditIntegrityCheck::new(AuditIntegrityEvidence::Intact {
            event_count: 12,
            checkpoint_count: 2,
            signatures_checked: true,
        });
        assert!(matches!(
            check.run(),
            CheckOutcome::Ok(message)
                if message.contains("12 Ereignisse")
                    && message.contains("2 Checkpoints")
                    && message.contains("Signaturen geprüft")
        ));
    }

    #[test]
    fn audit_integrity_intact_without_a_key_notes_signatures_were_skipped() {
        let check = AuditIntegrityCheck::new(AuditIntegrityEvidence::Intact {
            event_count: 3,
            checkpoint_count: 1,
            signatures_checked: false,
        });
        assert!(
            matches!(check.run(), CheckOutcome::Ok(message) if message.contains("kein Verifikationsschlüssel"))
        );
    }

    #[test]
    fn audit_integrity_unreadable_is_a_warning_not_a_pass_or_fail() {
        let check =
            AuditIntegrityCheck::new(AuditIntegrityEvidence::Unreadable("kaputt".to_owned()));
        assert!(matches!(check.run(), CheckOutcome::Warn(message) if message.contains("kaputt")));
    }

    #[test]
    fn audit_integrity_broken_is_a_fail_naming_the_broken_segment() {
        let check = AuditIntegrityCheck::new(AuditIntegrityEvidence::Broken(
            "Audit-Kette gebrochen bei Ereignis 3".to_owned(),
        ));
        assert!(
            matches!(check.run(), CheckOutcome::Fail(message) if message.contains("Ereignis 3"))
        );
    }

    #[test]
    fn kek_file_perms_check_id_stable() {
        assert_eq!(
            KekFilePermsCheck::new(KekFilePermsEvidence::NotApplicable).id(),
            "secrets/kek-file-perms"
        );
    }

    #[test]
    fn kek_file_perms_not_applicable_is_a_pass() {
        let check = KekFilePermsCheck::new(KekFilePermsEvidence::NotApplicable);
        assert!(
            matches!(check.run(), CheckOutcome::Ok(message) if message.contains("nicht anwendbar"))
        );
    }

    #[test]
    fn kek_file_perms_ok_reports_the_checked_path() {
        let check = KekFilePermsCheck::new(KekFilePermsEvidence::Ok {
            path: "/home/u/.harw/kek.seed".to_owned(),
        });
        assert!(
            matches!(check.run(), CheckOutcome::Ok(message) if message.contains("/home/u/.harw/kek.seed"))
        );
    }

    #[test]
    fn kek_file_perms_unsafe_is_a_fail_with_the_reason() {
        let check = KekFilePermsCheck::new(KekFilePermsEvidence::Unsafe {
            path: "/home/u/.harw/kek.seed".to_owned(),
            reason: "unsafe permissions 0644".to_owned(),
        });
        assert!(
            matches!(check.run(), CheckOutcome::Fail(message) if message.contains("unsafe permissions 0644"))
        );
    }

    #[test]
    fn plaintext_refs_check_id_stable() {
        assert_eq!(
            PlaintextSecretRefCheck::new(Path::new("/tmp/harw-doctor-test")).id(),
            "secrets/plaintext-refs"
        );
    }

    #[test]
    fn plaintext_secret_refs_lists_file_file_json_and_env_but_not_keyring_or_secrets() -> TestResult
    {
        let mut config = ResolvedConfig::default();
        config.auth.credentials.insert(
            "a".to_owned(),
            "file:/x/key".parse().map_err(ctx("file ref parsen"))?,
        );
        config.auth.credentials.insert(
            "b".to_owned(),
            "env:API_KEY".parse().map_err(ctx("env ref parsen"))?,
        );
        config.auth.credentials.insert(
            "c".to_owned(),
            "keyring:k".parse().map_err(ctx("keyring ref parsen"))?,
        );
        config.auth.credentials.insert(
            "d".to_owned(),
            "secrets:id1".parse().map_err(ctx("secrets ref parsen"))?,
        );
        config.auth.credential_pool.insert(
            "pool".to_owned(),
            vec![harw_config::CredentialEntry {
                secret: SecretRef::FileJson {
                    path: "/x/a.json".to_owned(),
                    pointer: "/token".to_owned(),
                },
                label: None,
                priority: 0,
                base_url: None,
            }],
        );

        let found = plaintext_secret_refs(&config);

        assert_eq!(
            found,
            vec![
                "auth.credential_pool.pool[0].secret=file-json:/x/a.json#/token".to_owned(),
                "auth.credentials.a=file:/x/key".to_owned(),
                "auth.credentials.b=env:API_KEY".to_owned(),
            ]
        );
        assert!(!found.iter().any(|line| line.contains("keyring:")));
        assert!(!found.iter().any(|line| line.contains("secrets:")));
        Ok(())
    }

    #[test]
    fn plaintext_refs_outcome_warns_naming_ref_and_migrate_hint() {
        let outcome = plaintext_refs_outcome(&["auth.credentials.a=file:/x/key".to_owned()]);
        assert!(matches!(
            outcome,
            CheckOutcome::Warn(message)
                if message.contains("auth.credentials.a=file:/x/key")
                    && message.contains("harw auth migrate")
        ));
    }

    #[test]
    fn plaintext_refs_outcome_passes_when_empty() {
        assert!(matches!(plaintext_refs_outcome(&[]), CheckOutcome::Ok(_)));
    }

    /// Legt ein eindeutiges temporäres Verzeichnis an.
    fn temp_dir(tag: &str) -> TestResult<PathBuf> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "harw-doctor-plain-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).map_err(ctx("temp dir anlegen"))?;
        Ok(dir)
    }

    fn chmod(path: &Path, mode: u32) -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(ctx("chmod"))
    }

    #[test]
    fn shared_writable_check_names_the_folder_until_the_remedy() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let home = temp_dir("shared-writable")?;
        chmod(&home, 0o700)?;
        let skills = home.join("skills");
        std::fs::create_dir(&skills).map_err(ctx("Ordner anlegen"))?;
        chmod(&skills, 0o777)?;
        let canonical = std::fs::canonicalize(&skills).map_err(ctx("canonicalize"))?;
        let check = SharedWritableFoldersCheck::new(&home);

        let outcome = check.run();
        assert!(
            matches!(&outcome, CheckOutcome::Warn(message)
                if message.contains(&canonical.display().to_string())
                    && message.contains("chmod o-w")
                    && !message.contains('\n')),
            "{outcome:?}"
        );
        let mode = std::fs::metadata(&skills)
            .map_err(ctx("Metadaten"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o777, "der Check ändert keine Rechte");

        chmod(&skills, 0o775)?;
        let outcome = check.run();
        assert!(matches!(&outcome, CheckOutcome::Ok(_)), "{outcome:?}");
        std::fs::remove_dir_all(&home).map_err(ctx("aufräumen"))?;
        Ok(())
    }

    #[test]
    fn shared_writable_check_does_not_follow_links_out_of_the_home() -> TestResult {
        let home = temp_dir("shared-link-home")?;
        let outside = temp_dir("shared-link-outside")?;
        chmod(&home, 0o700)?;
        chmod(&outside, 0o777)?;
        std::os::unix::fs::symlink(&outside, home.join("link")).map_err(ctx("Link anlegen"))?;

        let outcome = SharedWritableFoldersCheck::new(&home).run();
        assert!(matches!(&outcome, CheckOutcome::Ok(_)), "{outcome:?}");
        std::fs::remove_dir_all(&home).map_err(ctx("aufräumen"))?;
        std::fs::remove_dir_all(&outside).map_err(ctx("aufräumen"))?;
        Ok(())
    }

    #[test]
    fn shared_writable_check_on_a_missing_home_warns() {
        let check = SharedWritableFoldersCheck::new(Path::new("/nonexistent/harw/home/xyz"));
        let outcome = check.run();
        assert!(matches!(&outcome, CheckOutcome::Warn(_)), "{outcome:?}");
    }

    #[test]
    fn shared_writable_check_shortens_a_long_list() -> TestResult {
        let home = temp_dir("shared-many")?;
        chmod(&home, 0o700)?;
        for index in 0..MAX_LISTED_SHARED_FOLDERS + 3 {
            let folder = home.join(format!("folder-{index:02}"));
            std::fs::create_dir(&folder).map_err(ctx("Ordner anlegen"))?;
            chmod(&folder, 0o777)?;
        }

        let outcome = SharedWritableFoldersCheck::new(&home).run();
        assert!(
            matches!(&outcome, CheckOutcome::Warn(message)
                if message.contains("und 3 weitere")
                    && message.matches("chmod o-w").count() == MAX_LISTED_SHARED_FOLDERS),
            "{outcome:?}"
        );
        std::fs::remove_dir_all(&home).map_err(ctx("aufräumen"))?;
        Ok(())
    }

    #[test]
    fn shared_writable_outcome_never_passes_an_incomplete_search() {
        let mut found = SharedWritableFolders {
            folders: Vec::new(),
            complete: false,
        };
        let outcome = shared_writable_outcome(Path::new("/h"), &found);
        assert!(
            matches!(&outcome, CheckOutcome::Warn(message)
                if message.contains("nicht vollständig geprüft")),
            "{outcome:?}"
        );
        found.folders.push(PathBuf::from("/h/a"));
        let outcome = shared_writable_outcome(Path::new("/h"), &found);
        assert!(
            matches!(&outcome, CheckOutcome::Warn(message) if message.contains("Mindestwert")),
            "{outcome:?}"
        );
    }

    #[test]
    fn plaintext_refs_layer_with_file_ref_warns() -> TestResult {
        let dir = temp_dir("file-ref")?;
        std::fs::write(
            dir.join("auth.toml"),
            "[credentials]\nopenai = \"file:/tmp/does-not-matter/key\"\n",
        )
        .map_err(ctx("auth.toml schreiben"))?;

        let outcome = plaintext_refs_outcome_for_layers(std::slice::from_ref(&dir));

        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(
            outcome,
            CheckOutcome::Warn(message)
                if message.contains("auth.credentials.openai=file:/tmp/does-not-matter/key")
                    && message.contains("harw auth migrate")
        ));
        Ok(())
    }

    #[test]
    fn plaintext_refs_layer_with_only_secrets_refs_passes() -> TestResult {
        let dir = temp_dir("secrets-ref")?;
        std::fs::write(
            dir.join("auth.toml"),
            "[credentials]\nopenai = \"secrets:openai-1\"\n",
        )
        .map_err(ctx("auth.toml schreiben"))?;

        let outcome = plaintext_refs_outcome_for_layers(std::slice::from_ref(&dir));

        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(outcome, CheckOutcome::Ok(_)));
        Ok(())
    }

    #[test]
    fn plaintext_refs_unloadable_config_warns_without_raw_value() -> TestResult {
        let dir = temp_dir("literal-value")?;
        std::fs::write(
            dir.join("auth.toml"),
            "[credentials]\nopenai = \"sk-LITERAL-SECRET\"\n",
        )
        .map_err(ctx("auth.toml schreiben"))?;

        let outcome = plaintext_refs_outcome_for_layers(std::slice::from_ref(&dir));

        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(
            outcome,
            CheckOutcome::Warn(message) if !message.contains("sk-LITERAL-SECRET")
        ));
        Ok(())
    }

    #[test]
    fn plaintext_refs_check_new_on_missing_home_does_not_fail() {
        let check = PlaintextSecretRefCheck::new(Path::new("/nonexistent/harw/home/xyz"));
        assert!(!matches!(check.run(), CheckOutcome::Fail(_)));
    }
}
