//! `harw update`: neue Version prüfen, installieren, beim Start darauf hinweisen.
//!
//! # Ablauf
//! 1. **Kanal.** `stable` (Vorgabe) oder `beta`. `--channel` wechselt und merkt
//!    die Wahl in `~/.harw/update-channel`, sobald die Abfrage geklappt hat;
//!    zusammen mit `--check` bleibt sie einmalig.
//! 2. **Prüfen.** Quelle ist der Update-Dienst
//!    ([`harw_install::release::CHANNEL_FEED`]). Antwortet er im Kanal `stable`
//!    nicht oder hat er nichts für dieses Ziel, gilt
//!    `GET <api>/releases/latest` auf GitHub. `beta` kennt keinen Ersatzweg. Ist
//!    `HARW_UPDATE_API` gesetzt, wird nur dieser Endpunkt gefragt, und nur für
//!    `stable`. Ein Manifest, das dem Vertrag widerspricht, ist ein Fehler und
//!    kein Anlass für den Ersatzweg. Das Ergebnis landet in
//!    `~/.harw/version.json` ([`harw_install::UpdateChecker`]); ein früheres
//!    `--dismiss` bleibt erhalten.
//! 3. **Installieren.** Laden, Größe und SHA-256 prüfen, jeden Archiveintrag
//!    prüfen, neben den Binaries entpacken, das neue `harw` probeweise starten,
//!    dann alle Programme als ein Satz tauschen ([`swap`]). Die vorige Fassung
//!    bleibt als `<name>.old` liegen. Scheitert ein Schritt, läuft die alte
//!    Installation weiter. Prüfsummen kommen vom selben Server wie das Archiv;
//!    eine Signatur wird noch nicht geprüft.
//! 4. **Sonst Quell-Update.** Nur `stable` ohne veröffentlichte Release: gebaut
//!    wird aus den Quellen, die `make install` in `~/.harw/install.toml`
//!    vermerkt hat, ein Git-Checkout mit `git pull --ff-only` und
//!    `make install`, ein Quellarchiv über `scripts/install.sh`.
//! 5. **Dienste.** [`services`] nennt laufende harw-Dienste mit alter Version und
//!    bietet genau deren Neustart an.
//! 6. **Zurück.** `--rollback` tauscht den Satz mit den `<name>.old` zurück.
//! 7. **Hinweis beim Start.** [`on_start`] liest beim TUI-Start nur
//!    `version.json` und den Kanal (kein Netz im Vordergrund) und zeigt eine
//!    neuere, nicht verworfene Version dieses Kanals an. Ist die letzte Prüfung
//!    älter als [`harw_install::update::DEFAULT_TTL_SECS`] (20 Stunden) oder aus
//!    einem anderen Kanal, startet es `harw update --check` losgelöst im
//!    Hintergrund. `HARW_NO_UPDATE_CHECK` schaltet beides ab.
//!
//! Eine ältere Version installiert `harw update` nur nach ausdrücklichem
//! `--channel` und Bestätigung ([`downgrade_allowed`]).
//!
//! # Exit-Codes
//! `harw update --check` endet mit [`UPDATE_AVAILABLE_EXIT`] (10), wenn eine
//! neuere Version bereitsteht, sonst mit 0; Fehler enden wie jeder andere
//! Befehl mit 2.
//!
//! # Nebenläufigkeit
//! Synchron; der Netzzugriff läuft auf einer eigenen Single-Thread-Runtime.
//! Nicht aus einer laufenden Tokio-Runtime heraus aufrufen. Eine Sperre auf dem
//! Installationsverzeichnis lässt nur einen ändernden Lauf zugleich zu.

use std::cmp::Ordering;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use harw_agent_compiler::env::{InstallRecord, host_target};
use harw_install::release::{
    CHANNEL_FEED, CHECKSUMS_FILE, ChannelArtifact, MAX_ARCHIVE_BYTES, ReleaseInfo,
    channel_manifest_url, compare_versions, parse_channel_manifest, parse_latest_release,
    tarball_name, update_notice, verify_sha256sums,
};
use harw_install::update::{DEFAULT_TTL_SECS, UpdateChannel};
use harw_install::{UpdateChecker, VersionInfo};

use crate::home::resolve_home;

mod services;
mod swap;

/// Standard-Endpunkt für die neueste Release auf GitHub.
pub const RELEASE_API_DEFAULT: &str =
    "https://api.github.com/repos/mm9942/Harwness/releases/latest";

/// Ersetzt Update-Dienst und [`RELEASE_API_DEFAULT`] durch einen Endpunkt im
/// GitHub-Format (Forks, Spiegel, Tests); er liefert nur `stable`.
pub const RELEASE_API_ENV: &str = "HARW_UPDATE_API";

/// Schaltet Hinweis und Hintergrundprüfung beim Start ab.
pub const NO_UPDATE_CHECK_ENV: &str = "HARW_NO_UPDATE_CHECK";

/// Exit-Code von `harw update --check`, wenn eine neuere Version bereitsteht.
pub const UPDATE_AVAILABLE_EXIT: i32 = 10;

/// Die installierte Version.
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Zeitlimit für Prüfungen und kleine Dateien.
const FOREGROUND_TIMEOUT: Duration = Duration::from_secs(120);

/// Zeitlimit der einen Anfrage von [`observe_update`].
#[cfg(all(target_os = "linux", feature = "onion"))]
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(10);

/// Zeitlimit für ein Release-Archiv, auch über eine langsame Leitung.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Zeitlimit für den Verbindungsaufbau.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Obergrenze des Manifests vom Update-Dienst.
const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// Obergrenze der GitHub-Antwort und von `SHA256SUMS`.
const MAX_METADATA_BYTES: u64 = 8 << 20;

/// So viele Zeichen der Hinweise zu einer Version werden höchstens gezeigt.
const MAX_NOTES_CHARS: usize = 2000;

const RELEASE_LAYOUT: &str = "release-layout";
const RELEASE_LAYOUT_CUTOVER: &str = "0.11.0";
const TERMINAL_LAUNCHER: &str = "harw-terminal-launcher";
const COMMAND_LAUNCHER: &str = "harw-operator-command-launcher";

/// Alle Programme, die eine Release enthalten kann.
const RELEASE_BINARIES: [&str; 7] = [
    "harw-agent-runner",
    "killer",
    "harw-job-exec",
    "harw-cloud-files",
    TERMINAL_LAUNCHER,
    COMMAND_LAUNCHER,
    "harw",
];

/// Die Kanäle auf der Kommandozeile; `harw-install` kennt kein clap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ChannelArg {
    /// Veröffentlichte Versionen.
    Stable,
    /// Vorabversionen.
    Beta,
}

impl From<ChannelArg> for UpdateChannel {
    fn from(channel: ChannelArg) -> Self {
        match channel {
            ChannelArg::Stable => Self::Stable,
            ChannelArg::Beta => Self::Beta,
        }
    }
}

/// Die Flags von `harw update`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdateArgs {
    /// Nur prüfen und Stand anzeigen, nichts installieren.
    pub check: bool,
    /// Ohne Rückfrage installieren.
    pub yes: bool,
    /// Den Hinweis auf die bekannte neueste Version ausblenden.
    pub dismiss: bool,
    /// Diesen Kanal wählen; ohne Angabe gilt der gemerkte.
    pub channel: Option<ChannelArg>,
    /// Danach die Dienste mit alter Version ohne Rückfrage neu starten.
    pub restart: bool,
    /// Den Satz vor dem letzten Update zurückholen.
    pub rollback: bool,
}

/// Eine Version, die sich installieren lässt.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Offer {
    version: String,
    tag: String,
    /// Ungeprüfter Freitext; Ausgabe nur über [`shown_notes`].
    notes: String,
    source: Source,
}

/// Woher das Archiv eines [`Offer`] kommt.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Github(ReleaseInfo),
    Feed(ChannelArtifact),
}

/// Ergebnis einer Prüfung.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Check {
    /// Die neueste Version des Kanals ist installiert.
    UpToDate(String),
    /// Eine neuere Version steht bereit.
    Available(Offer),
    /// Der Kanal steht bei einer älteren Version als der installierten.
    Older(Offer),
    /// Es gibt keine veröffentlichte Release (nur `stable`): Quell-Update.
    NoRelease,
    /// Im Kanal `beta` ist nichts veröffentlicht: nichts zu tun.
    NoBeta,
}

/// Die bestehende Installation. Das Verzeichnis steht vor dem Tausch fest:
/// danach zeigt `current_exe` auf `harw.old` oder eine gelöschte Datei.
struct Installation<'a> {
    home: &'a Path,
    home_override: Option<&'a Path>,
    record: Option<InstallRecord>,
    bindir: PathBuf,
}

impl<'a> Installation<'a> {
    fn locate(home: &'a Path, home_override: Option<&'a Path>) -> Result<Self, String> {
        let record = InstallRecord::read(home).map_err(|error| error.to_string())?;
        let bindir = bindir_for(record.as_ref(), std::env::current_exe().ok().as_deref())?;
        Ok(Self {
            home,
            home_override,
            record,
            bindir,
        })
    }
}

/// `harw update [--check] [--channel …] [--yes] [--restart]`,
/// `harw update --rollback` oder `harw update --dismiss`.
///
/// # Description
/// Nach einem Lauf ohne `--check`/`--dismiss` — aktuell oder erfolgreich
/// aktualisiert — ergänzt es über
/// [`crate::agent_cmd::ensure_dod_defaults_guarded`] (Symlink- und
/// Eigentümerprüfung des Homes) in einer vorhandenen
/// `config.toml` `[dod.approve] tui_tty = true`, falls der Schlüssel fehlt
/// (PL-100 O12). Ein Fehler dabei ist nur eine Warnung.
///
/// # Errors
/// Netzwerk-, Prüfsummen-, Datei- und Build-Fehler als deutsche Meldung, dazu
/// ein Dienst, dessen Neustart unklar blieb.
/// `--check` beendet den Prozess mit [`UPDATE_AVAILABLE_EXIT`], wenn eine
/// neuere Version bereitsteht.
pub fn run(home_override: Option<PathBuf>, args: UpdateArgs) -> Result<(), String> {
    let home = resolve_home(home_override.clone())?;
    let checker = UpdateChecker::new(&home);
    if args.dismiss {
        return dismiss(&checker);
    }
    if args.rollback {
        return rollback(
            &Installation::locate(&home, home_override.as_deref())?,
            args,
        );
    }
    let remembered = checker.read_channel().map_err(|error| error.to_string());
    let (channel, changed) = select_channel(args.channel, remembered)?;
    let outcome = query(
        configured_api()?.as_deref(),
        channel,
        &host_target(),
        FOREGROUND_TIMEOUT,
    )?;
    // Ein bloßer Blick in den anderen Kanal ändert den gemerkten Stand nicht.
    if !(args.check && changed) {
        record_check(&checker, channel, &outcome)?;
        if changed {
            checker
                .write_channel(channel)
                .map_err(|error| error.to_string())?;
            println!("Update-Kanal ist jetzt {channel}.");
        }
    }
    report(&outcome, channel);
    if args.check {
        if matches!(outcome, Check::Available(_)) {
            std::process::exit(UPDATE_AVAILABLE_EXIT);
        }
        return Ok(());
    }
    let (offer, question, without_terminal) = match outcome {
        Check::UpToDate(_) => {
            // Nur in einem eigenen, nicht verlinkten Home (Owner-Review 4505015321).
            crate::agent_cmd::ensure_dod_defaults_guarded(&home);
            return Ok(());
        }
        Check::NoBeta => return Ok(()),
        Check::NoRelease => {
            let install = Installation::locate(&home, home_override.as_deref())?;
            return update_from_source(&install, args);
        }
        Check::Older(_) if !downgrade_allowed(args, changed) => {
            println!(
                "Nichts geändert. Ein Downgrade beginnt nur mit \
                 `harw update --channel {channel}` und einer Bestätigung im Terminal."
            );
            // Nur in einem eigenen, nicht verlinkten Home (Owner-Review 4505015321).
            crate::agent_cmd::ensure_dod_defaults_guarded(&home);
            return Ok(());
        }
        Check::Available(offer) => {
            let question = format!("harw {} installieren?", offer.version);
            (
                offer,
                question,
                "ohne Terminal bitte `harw update --yes` verwenden.",
            )
        }
        Check::Older(offer) => {
            let question = format!(
                "Downgrade von harw {CURRENT_VERSION} auf {} aus dem Kanal {channel}?",
                offer.version
            );
            (
                offer,
                question,
                "ein Downgrade bitte in einem Terminal bestätigen.",
            )
        }
    };
    if !confirm(&question, args.yes, without_terminal)? {
        return Ok(());
    }
    let install = Installation::locate(&home, home_override.as_deref())?;
    install_release(&install, &offer)?;
    // Nur in einem eigenen, nicht verlinkten Home (Owner-Review 4505015321).
    crate::agent_cmd::ensure_dod_defaults_guarded(&home);
    println!("harw {} installiert.", offer.version);
    services::after_change(&install, args)
}

/// Der gewünschte Kanal und ob er vom gemerkten abweicht. Eine unlesbare Wahl
/// wird nur durch ein ausdrückliches `--channel` ersetzt.
fn select_channel(
    requested: Option<ChannelArg>,
    remembered: Result<UpdateChannel, String>,
) -> Result<(UpdateChannel, bool), String> {
    match (requested, remembered) {
        (Some(requested), remembered) => {
            let channel = UpdateChannel::from(requested);
            Ok((channel, remembered != Ok(channel)))
        }
        (None, Ok(channel)) => Ok((channel, false)),
        (None, Err(error)) => Err(format!(
            "{error}. Bitte mit `harw update --channel stable` oder \
             `harw update --channel beta` neu wählen."
        )),
    }
}

/// Ob eine ältere Version überhaupt angeboten wird. `--yes` allein genügt nur
/// beim Kanalwechsel selbst: ein wiederholter Lauf mit `--channel stable --yes`
/// darf nicht jedes Mal zurückgehen.
fn downgrade_allowed(args: UpdateArgs, changed: bool) -> bool {
    args.channel.is_some() && (changed || !args.yes)
}

/// Der Endpunkt aus [`RELEASE_API_ENV`]. Ein unlesbarer Wert ist ein Fehler,
/// sonst fragte `harw` trotz eines eingestellten Spiegels den Update-Dienst.
fn configured_api() -> Result<Option<String>, String> {
    match std::env::var(RELEASE_API_ENV) {
        Ok(api) => Ok(Some(api)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{RELEASE_API_ENV} ist kein gültiger Text"))
        }
    }
}

fn report(outcome: &Check, channel: UpdateChannel) {
    match outcome {
        Check::UpToDate(latest) => println!(
            "harw {CURRENT_VERSION} ist aktuell (neueste Version im Kanal {channel}: {latest})."
        ),
        Check::Available(offer) => {
            println!(
                "harw {} ist im Kanal {channel} verfügbar (installiert: {CURRENT_VERSION}).",
                offer.version
            );
            let notes = shown_notes(&offer.notes);
            if !notes.is_empty() {
                println!("{notes}");
            }
        }
        Check::Older(offer) => println!(
            "Installiert ist harw {CURRENT_VERSION}, neuer als {} im Kanal {channel}.",
            offer.version
        ),
        Check::NoRelease => println!(
            "Es gibt noch keine veröffentlichte Release; installiert ist {CURRENT_VERSION}."
        ),
        Check::NoBeta => println!(
            "Im Kanal beta ist noch keine Version veröffentlicht; installiert ist \
             {CURRENT_VERSION}."
        ),
    }
}

/// Hinweise des Servers für das Terminal: ohne Steuerzeichen, gekürzt.
fn shown_notes(notes: &str) -> String {
    let shown: String = notes
        .chars()
        .filter(|character| *character == '\n' || !character.is_control())
        .take(MAX_NOTES_CHARS)
        .collect();
    shown.trim().to_owned()
}

/// Baut aus den vermerkten Quellen; nur für `stable` ohne Release.
fn update_from_source(install: &Installation<'_>, args: UpdateArgs) -> Result<(), String> {
    let plan = source_plan(install.record.as_ref())?;
    if !confirm(
        &format!("Aus den Quellen aktualisieren ({plan})?"),
        args.yes,
        "ohne Terminal bitte `harw update --yes` verwenden.",
    )? {
        return Ok(());
    }
    create_bindir(&install.bindir)?;
    let _lock = lock_bindir(&install.bindir)?;
    run_source_update(&plan, &install.bindir, install.home)?;
    // `make install` legt keine `.old` an; der alte Stand passt nicht mehr.
    if let Err(error) = swap::discard_record(&install.bindir) {
        eprintln!("harw: {error}; `harw update --rollback` jetzt nicht verwenden");
    }
    // Nur in einem eigenen, nicht verlinkten Home (Owner-Review 4505015321).
    crate::agent_cmd::ensure_dod_defaults_guarded(install.home);
    services::after_change(install, args)
}

/// Holt den Satz vor dem letzten Update zurück.
fn rollback(install: &Installation<'_>, args: UpdateArgs) -> Result<(), String> {
    let _lock = lock_bindir(&install.bindir)?;
    let previous = swap::SwapRecord::load(&install.bindir)?;
    let version = version_of(&install.bindir.join("harw.old"))
        .map_err(|error| format!("{error}; nichts geändert"))?;
    if !confirm(
        &format!("Zu harw {version} zurückkehren (dieses harw: {CURRENT_VERSION})?"),
        args.yes,
        "ohne Terminal bitte `harw update --rollback --yes` verwenden.",
    )? {
        return Ok(());
    }
    previous.restore(&install.bindir, Staging::create(&install.bindir)?)?;
    println!(
        "harw {version} ist wieder installiert; ein weiteres `harw update --rollback` macht das \
         rückgängig."
    );
    refresh_install_record(install);
    services::after_change(install, args)
}

/// Liest beim TUI-Start den gespeicherten Stand, zeigt eine neuere Version des
/// gewählten Kanals an und startet bei Bedarf eine Hintergrundprüfung.
/// Blockiert nie, schlägt nie fehl.
pub fn on_start(home_override: Option<PathBuf>) {
    if std::env::var_os(NO_UPDATE_CHECK_ENV).is_some() {
        return;
    }
    let Ok(home) = resolve_home(home_override.clone()) else {
        return;
    };
    let checker = UpdateChecker::new(&home);
    let channel = match checker.read_channel() {
        Ok(channel) => channel,
        Err(_) => {
            tracing::debug!("update.channel.unreadable");
            return;
        }
    };
    let info = checker.read().ok().flatten();
    if let Some(notice) = info
        .as_ref()
        .and_then(|info| update_notice(info, CURRENT_VERSION, channel))
    {
        eprintln!("harw: {notice}");
    }
    let other_channel = info.is_some_and(|info| info.channel != channel);
    if !other_channel && !checker.is_stale(jiff::Timestamp::now(), DEFAULT_TTL_SECS) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = Command::new(exe);
    if let Some(home) = home_override {
        command.arg("--home").arg(home);
    }
    command
        .args(["update", "--check"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(mut child) => {
            tracing::debug!(pid = child.id(), "update.check.spawned");
            // Das Kind endet von selbst; harw kann vorher beenden.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => tracing::debug!(%error, "update.check.spawn_failed"),
    }
}

/// Was eine regelmäßige Prüfung über neue Versionen weiß.
#[cfg(all(target_os = "linux", feature = "onion"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateObservation {
    Current,
    Available(String),
    /// Neuer, aber mit `--dismiss` ausgeblendet.
    Dismissed,
    /// Noch keine gespeicherte Prüfung.
    NotChecked,
    /// Die gespeicherte Prüfung ist zu alt, um „aktuell“ zu belegen.
    Stale,
    /// Die gespeicherte Prüfung betrifft einen anderen Kanal.
    OtherChannel,
    /// Die Anfrage lieferte keine brauchbare Antwort.
    Failed,
    Unreadable,
}

/// Beobachtet den Stand für eine regelmäßige Prüfung, ohne Ausgabe, Logzeile
/// oder Änderung an `version.json`. Mit `online` genau eine Anfrage ohne
/// Zugangsdaten, Umleitung, Wiederholung und Ersatzweg, sonst kein Netz.
///
/// Mit `online` nur auf einem blockierenden Thread aufrufen, siehe
/// [`http_get`].
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn observe_update(home: &Path, online: bool) -> UpdateObservation {
    if !online {
        return observe_recorded(home, jiff::Timestamp::now());
    }
    match configured_api() {
        Ok(api) => observe_online(home, api.as_deref()),
        Err(_) => UpdateObservation::Failed,
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn observe_recorded(home: &Path, now: jiff::Timestamp) -> UpdateObservation {
    let checker = UpdateChecker::new(home);
    let (Ok(channel), Ok(info)) = (checker.read_channel(), checker.read()) else {
        return UpdateObservation::Unreadable;
    };
    let Some(info) = info else {
        return UpdateObservation::NotChecked;
    };
    if info.channel != channel {
        return UpdateObservation::OtherChannel;
    }
    if info.last_checked_at > now {
        return UpdateObservation::Unreadable;
    }
    match observed_version(info.latest_version, info.dismissed_version.as_deref()) {
        // Eine neuere Version bleibt neuer, wie alt die Prüfung auch ist.
        UpdateObservation::Current if checker.is_stale(now, DEFAULT_TTL_SECS) => {
            UpdateObservation::Stale
        }
        observed => observed,
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn observe_online(home: &Path, api: Option<&str>) -> UpdateObservation {
    let checker = UpdateChecker::new(home);
    let (Ok(channel), Ok(info)) = (checker.read_channel(), checker.read()) else {
        return UpdateObservation::Unreadable;
    };
    let dismissed = info.and_then(|info| info.dismissed_version);
    match published_version(api, channel) {
        Some(latest) => observed_version(latest, dismissed.as_deref()),
        None => UpdateObservation::Failed,
    }
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn observed_version(latest: String, dismissed: Option<&str>) -> UpdateObservation {
    match compare_versions(&latest, CURRENT_VERSION) {
        None => UpdateObservation::Unreadable,
        Some(Ordering::Greater) if dismissed == Some(latest.as_str()) => {
            UpdateObservation::Dismissed
        }
        Some(Ordering::Greater) => UpdateObservation::Available(latest),
        Some(Ordering::Equal | Ordering::Less) => UpdateObservation::Current,
    }
}

/// Fragt genau einmal nach der neuesten Version des Kanals. [`query`] taugt
/// dafür nicht: es fragt notfalls ein zweites Mal und schreibt Meldungen.
#[cfg(all(target_os = "linux", feature = "onion"))]
fn published_version(api: Option<&str>, channel: UpdateChannel) -> Option<String> {
    let (url, feed, limit) = match api {
        Some(_) if channel == UpdateChannel::Beta => return None,
        Some(api) => (api.to_owned(), false, MAX_METADATA_BYTES),
        None => (
            channel_manifest_url(CHANNEL_FEED, channel),
            true,
            MAX_MANIFEST_BYTES,
        ),
    };
    // reqwest würde Name und Passwort aus der Adresse als Anmeldung senden.
    let parsed = reqwest::Url::parse(&url).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let body = http_get(&url, Endpoint::Once { feed }, OBSERVATION_TIMEOUT, limit).ok()??;
    if feed {
        parse_channel_manifest(&body, CHANNEL_FEED, channel, &host_target())
            .ok()
            .map(|release| release.version)
    } else {
        parse_latest_release(&body)
            .ok()
            .map(|release| release.version)
    }
}

fn dismiss(checker: &UpdateChecker) -> Result<(), String> {
    let info = checker
        .read()
        .map_err(|error| error.to_string())?
        .ok_or("Noch keine Version bekannt: erst `harw update --check` ausführen.")?;
    checker
        .dismiss(&info.latest_version)
        .map_err(|error| error.to_string())?;
    println!(
        "Hinweis auf harw {} ausgeblendet; eine spätere Version wird wieder angezeigt.",
        info.latest_version
    );
    Ok(())
}

/// Fragt die Quelle des Kanals. `api` ist der Endpunkt aus
/// [`RELEASE_API_ENV`]; ist er gesetzt, wird nichts anderes gefragt.
fn query(
    api: Option<&str>,
    channel: UpdateChannel,
    target: &str,
    timeout: Duration,
) -> Result<Check, String> {
    if let Some(api) = api {
        if channel == UpdateChannel::Beta {
            return Err(format!(
                "{RELEASE_API_ENV} ist gesetzt; dieser Endpunkt liefert nur den Kanal stable."
            ));
        }
        return query_github(api, timeout);
    }
    let reply = http_get(
        &channel_manifest_url(CHANNEL_FEED, channel),
        Endpoint::Feed,
        timeout,
        MAX_MANIFEST_BYTES,
    );
    let answer = read_feed(reply, channel, target)?;
    if let (UpdateChannel::Stable, FeedAnswer::Unreachable(error)) = (channel, &answer) {
        eprintln!("harw: Update-Dienst nicht erreichbar, frage GitHub ({error})");
    }
    match after_feed(answer, channel, target)? {
        Some(outcome) => Ok(outcome),
        None => query_github(RELEASE_API_DEFAULT, timeout),
    }
}

/// Fragt einen Endpunkt im Format von GitHubs `releases/latest`.
fn query_github(api: &str, timeout: Duration) -> Result<Check, String> {
    let Some(body) = http_get(api, Endpoint::Github, timeout, MAX_METADATA_BYTES)? else {
        return Ok(Check::NoRelease);
    };
    let release = parse_latest_release(&body).map_err(|error| error.to_string())?;
    classify(Offer {
        version: release.version.clone(),
        tag: release.tag.clone(),
        notes: String::new(),
        source: Source::Github(release),
    })
}

/// Was der Update-Dienst geantwortet hat.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FeedAnswer {
    Offer(Offer),
    /// `404`: in diesem Kanal ist nichts veröffentlicht.
    NotPublished,
    /// Diese Version gibt es, aber nicht für das eigene Ziel.
    NoArtifact(String),
    /// Transport- oder Statusfehler.
    Unreachable(String),
}

/// Liest die Antwort des Update-Dienstes. Ein vorhandenes, aber ungültiges
/// Manifest ist ein Fehler und nie „nicht erreichbar“.
fn read_feed(
    reply: Result<Option<Vec<u8>>, HttpError>,
    channel: UpdateChannel,
    target: &str,
) -> Result<FeedAnswer, String> {
    let body = match reply {
        Ok(Some(body)) => body,
        Ok(None) => return Ok(FeedAnswer::NotPublished),
        Err(HttpError::Unreachable(error)) => return Ok(FeedAnswer::Unreachable(error)),
        Err(HttpError::TooLarge(error)) => return Err(error),
    };
    let release = parse_channel_manifest(&body, CHANNEL_FEED, channel, target)
        .map_err(|error| error.to_string())?;
    Ok(match release.artifact {
        Some(artifact) => FeedAnswer::Offer(Offer {
            version: release.version,
            tag: release.tag,
            notes: release.notes,
            source: Source::Feed(artifact),
        }),
        None => FeedAnswer::NoArtifact(release.version),
    })
}

/// Entscheidet nach der Antwort des Update-Dienstes; `None` heißt: weiter bei
/// GitHub. Das gibt es nur für `stable`.
fn after_feed(
    answer: FeedAnswer,
    channel: UpdateChannel,
    target: &str,
) -> Result<Option<Check>, String> {
    match (channel, answer) {
        (_, FeedAnswer::Offer(offer)) => classify(offer).map(Some),
        (UpdateChannel::Stable, _) => Ok(None),
        (UpdateChannel::Beta, FeedAnswer::NotPublished) => Ok(Some(Check::NoBeta)),
        (UpdateChannel::Beta, FeedAnswer::NoArtifact(version)) => Err(format!(
            "harw {version} im Kanal beta gibt es nicht für {target}."
        )),
        (UpdateChannel::Beta, FeedAnswer::Unreachable(error)) => Err(error),
    }
}

/// Vergleicht ein Angebot mit der installierten Version.
fn classify(offer: Offer) -> Result<Check, String> {
    match compare_versions(&offer.version, CURRENT_VERSION) {
        Some(Ordering::Greater) => Ok(Check::Available(offer)),
        Some(Ordering::Equal) => Ok(Check::UpToDate(offer.version)),
        Some(Ordering::Less) => Ok(Check::Older(offer)),
        None => Err(format!(
            "Version {:?} ist nicht vergleichbar",
            offer.version
        )),
    }
}

/// Hält das Ergebnis einer Prüfung in `version.json` fest.
fn record_check(
    checker: &UpdateChecker,
    channel: UpdateChannel,
    outcome: &Check,
) -> Result<(), String> {
    let latest = match outcome {
        Check::Available(offer) | Check::Older(offer) => offer.version.clone(),
        Check::UpToDate(latest) => latest.clone(),
        Check::NoRelease | Check::NoBeta => CURRENT_VERSION.to_owned(),
    };
    let previous = checker.read().ok().flatten();
    checker
        .write(&recorded(previous, latest, channel, jiff::Timestamp::now()))
        .map_err(|error| error.to_string())
}

/// Der neue Stand von `version.json`: die neueste Version, ihr Kanal und der
/// Prüfzeitpunkt; ein früheres Verwerfen bleibt erhalten.
fn recorded(
    previous: Option<VersionInfo>,
    latest: String,
    channel: UpdateChannel,
    now: jiff::Timestamp,
) -> VersionInfo {
    VersionInfo {
        latest_version: latest,
        last_checked_at: now,
        dismissed_version: previous.and_then(|info| info.dismissed_version),
        channel,
    }
}

/// Wen [`http_get`] fragt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    /// GitHub oder [`RELEASE_API_ENV`]: Umleitungen gehören dazu, ein lokaler
    /// Spiegel darf `http` sprechen.
    Github,
    /// Der Update-Dienst: nur `https`, keine Umleitung auf andere Hosts.
    Feed,
    /// Wie [`Self::Feed`] oder [`Self::Github`], aber für beide ohne Umleitung
    /// und ohne die stille Wiederholung des HTTP-Clients.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    Once { feed: bool },
}

/// Warum [`http_get`] nichts geliefert hat.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HttpError {
    /// Transport- oder Statusfehler.
    Unreachable(String),
    /// Die Antwort überschreitet das Limit.
    TooLarge(String),
}

impl From<HttpError> for String {
    fn from(error: HttpError) -> Self {
        match error {
            HttpError::Unreachable(detail) | HttpError::TooLarge(detail) => detail,
        }
    }
}

/// `GET url` mit höchstens `limit` Bytes Antwort; `404` wird zu `Ok(None)`.
fn http_get(
    url: &str,
    endpoint: Endpoint,
    timeout: Duration,
    limit: u64,
) -> Result<Option<Vec<u8>>, HttpError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            HttpError::Unreachable(format!("Tokio-Runtime nicht verfügbar: {error}"))
        })?;
    runtime.block_on(async {
        let builder = reqwest::Client::builder()
            .user_agent(format!("harw/{CURRENT_VERSION}"))
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(timeout);
        let (builder, accept) = match endpoint {
            Endpoint::Github => (builder, "application/vnd.github+json"),
            Endpoint::Feed => (
                builder
                    .https_only(true)
                    .redirect(reqwest::redirect::Policy::none()),
                "application/json",
            ),
            #[cfg(all(target_os = "linux", feature = "onion"))]
            Endpoint::Once { feed } => (
                builder
                    .https_only(feed)
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never()),
                if feed {
                    "application/json"
                } else {
                    "application/vnd.github+json"
                },
            ),
        };
        let client = builder.build().map_err(|error| {
            HttpError::Unreachable(format!("HTTP-Client nicht verfügbar: {error}"))
        })?;
        let mut response = client
            .get(url)
            .header("Accept", accept)
            .send()
            .await
            .map_err(|error| HttpError::Unreachable(format!("{url} nicht erreichbar: {error}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(HttpError::Unreachable(format!(
                "{url} antwortet mit {status}"
            )));
        }
        let too_large = || HttpError::TooLarge(format!("{url} ist größer als {limit} Bytes"));
        if response
            .content_length()
            .is_some_and(|length| length > limit)
        {
            return Err(too_large());
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            HttpError::Unreachable(format!("{url} nicht vollständig geladen: {error}"))
        })? {
            if body.len() as u64 + chunk.len() as u64 > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Some(body))
    })
}

/// Fragt nach, sofern nicht `yes`; `without_terminal` sagt, was ohne Terminal
/// zu tun ist.
fn confirm(question: &str, yes: bool, without_terminal: &str) -> Result<bool, String> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        return Err(format!("{question} — {without_terminal}"));
    }
    print!("{question} [j/N] ");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(matches!(answer.trim(), "j" | "J" | "ja" | "y" | "yes"))
}

/// Wohin installiert wird: das `bindir` aus `install.toml`, sonst das
/// Verzeichnis des laufenden `harw`.
fn bindir_for(
    record: Option<&InstallRecord>,
    current_exe: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(bindir) = record.and_then(|record| record.bindir.clone()) {
        return Ok(bindir);
    }
    current_exe
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "Installationsverzeichnis von harw nicht bestimmbar".to_owned())
}

fn create_bindir(bindir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(bindir)
        .map_err(|error| format!("{} nicht anlegbar: {error}", bindir.display()))
}

/// Sperrt das Installationsverzeichnis, bis der Rückgabewert fällt.
#[cfg(unix)]
fn lock_bindir(bindir: &Path) -> Result<std::fs::File, String> {
    use rustix::fs::{FlockOperation, flock};

    let dir = std::fs::File::open(bindir)
        .map_err(|error| format!("{} nicht lesbar: {error}", bindir.display()))?;
    flock(&dir, FlockOperation::NonBlockingLockExclusive).map_err(|error| {
        if error == rustix::io::Errno::WOULDBLOCK {
            format!(
                "Ein anderes `harw update` arbeitet gerade in {}",
                bindir.display()
            )
        } else {
            format!("{} nicht sperrbar: {error}", bindir.display())
        }
    })?;
    Ok(dir)
}

#[cfg(not(unix))]
fn lock_bindir(bindir: &Path) -> Result<std::fs::File, String> {
    let path = bindir.join(".harw-update.lock");
    let file = std::fs::File::create(&path)
        .map_err(|error| format!("{} nicht anlegbar: {error}", path.display()))?;
    file.try_lock()
        .map_err(|error| format!("{} nicht sperrbar: {error}", path.display()))?;
    Ok(file)
}

/// Lädt, prüft und installiert die Version. Alle Prüfungen und die
/// Runner-Kopie liegen vor dem ersten Umbenennen.
fn install_release(install: &Installation<'_>, offer: &Offer) -> Result<(), String> {
    let target = host_target();
    let name = tarball_name(&offer.tag, &target);
    let root = name.strip_suffix(".tar.gz").unwrap_or(&name);
    create_bindir(&install.bindir)?;
    let _lock = lock_bindir(&install.bindir)?;

    let tarball = match &offer.source {
        Source::Github(release) => download_github(release, &name)?,
        Source::Feed(artifact) => download_feed(artifact, &name)?,
    };
    // Die Prüfsumme stammt vom selben Server und macht die Einträge
    // nicht harmlos: vor `tar` jeden Eintrag prüfen (nur Dateien und
    // Verzeichnisse unter `harw-<tag>-<ziel>/`, kein `..`, keine Links).
    harw_install::validate_release_archive(&tarball, root).map_err(|error| error.to_string())?;

    let staging = Staging::create(&install.bindir)?;
    let archive = staging.path().join("release.tar.gz");
    std::fs::write(&archive, &tarball)
        .map_err(|error| format!("{} nicht schreibbar: {error}", archive.display()))?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(staging.path())
        .status()
        .map_err(|error| format!("tar nicht ausführbar: {error}"))?;
    if !status.success() {
        return Err(format!("tar konnte {name} nicht entpacken ({status})"));
    }
    let unpacked = unpacked_root(staging.path(), &name);
    let staged = release_binaries(&unpacked, &name, &target, &offer.version)?;
    for (_, file) in &staged {
        set_executable(file)?;
    }
    // Eine Version, die hier nicht startet, darf keine laufende ersetzen.
    let started =
        version_of(&unpacked.join("harw")).map_err(|error| format!("{error}; nichts ersetzt"))?;
    if started != offer.version {
        return Err(format!(
            "{name} enthält harw {started:?} statt {}; nichts ersetzt",
            offer.version
        ));
    }
    if let Some((_, runner)) = staged
        .iter()
        .find(|(binary, _)| *binary == "harw-agent-runner")
    {
        install_runner_copy(install.home, &target, &offer.version, runner)?;
    }
    swap::replace_set(&install.bindir, staging, &staged)?;
    refresh_install_record(install);
    Ok(())
}

fn download_github(release: &ReleaseInfo, name: &str) -> Result<Vec<u8>, String> {
    let tarball_asset = release.asset(name).map_err(|error| error.to_string())?;
    let sums_asset = release
        .asset(CHECKSUMS_FILE)
        .map_err(|error| error.to_string())?;
    let sums = http_get(
        &sums_asset.url,
        Endpoint::Github,
        FOREGROUND_TIMEOUT,
        MAX_METADATA_BYTES,
    )?
    .ok_or("SHA256SUMS fehlt")?;
    let sums = String::from_utf8(sums).map_err(|_| "SHA256SUMS ist kein Text".to_owned())?;
    println!("Lade {name} …");
    let tarball = http_get(
        &tarball_asset.url,
        Endpoint::Github,
        ARCHIVE_TIMEOUT,
        MAX_ARCHIVE_BYTES,
    )?
    .ok_or_else(|| format!("{name} fehlt"))?;
    verify_sha256sums(&sums, name, &tarball).map_err(|error| error.to_string())?;
    Ok(tarball)
}

fn download_feed(artifact: &ChannelArtifact, name: &str) -> Result<Vec<u8>, String> {
    println!("Lade {name} …");
    let tarball = http_get(
        &artifact.url,
        Endpoint::Feed,
        ARCHIVE_TIMEOUT,
        artifact.size,
    )?
    .ok_or_else(|| format!("{name} fehlt"))?;
    artifact
        .verify(name, &tarball)
        .map_err(|error| error.to_string())?;
    Ok(tarball)
}

/// Startet `<binary> --version` und liefert die genannte Version.
fn version_of(binary: &Path) -> Result<String, String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{} startet nicht: {error}", binary.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} startet nicht ({})",
            binary.display(),
            output.status
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    match text.split_whitespace().last() {
        Some(version) => Ok(version.to_owned()),
        None => Err(format!("{} nennt keine Version", binary.display())),
    }
}

/// Legt die Runner-Kopie der neuen Version unter
/// `<home>/bin/.runners/<ziel>/<version>/` ab.
fn install_runner_copy(
    home: &Path,
    target: &str,
    version: &str,
    staged: &Path,
) -> Result<(), String> {
    let dir = home.join("bin/.runners").join(target).join(version);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("{} nicht anlegbar: {error}", dir.display()))?;
    let runner = dir.join("harw-agent-runner");
    let copy = dir.join(format!(".harw-agent-runner.{}.tmp", std::process::id()));
    std::fs::copy(staged, &copy)
        .and_then(|_| std::fs::rename(&copy, &runner))
        .map_err(|error| {
            let _ = std::fs::remove_file(&copy);
            format!("Runner-Kopie {} fehlgeschlagen: {error}", runner.display())
        })
}

/// Validate the entire executable set before replacing anything. A manifest
/// opts into layout v1 even on a pre-cutover tag, such as a local build.
fn release_binaries(
    unpacked: &Path,
    archive: &str,
    target: &str,
    version: &str,
) -> Result<Vec<(&'static str, PathBuf)>, String> {
    use std::io::Read as _;

    let android = target.contains("android");
    let linux = !android && target.contains("-linux-");
    let layout_error =
        || format!("{archive} enthält kein gültiges `{RELEASE_LAYOUT}`; nichts ersetzt");
    let mut required = Vec::new();
    let mut optional = Vec::new();
    let layout_path = unpacked.join(RELEASE_LAYOUT);
    match std::fs::File::open(&layout_path) {
        Ok(file) => {
            let mut layout = Vec::new();
            file.take(65)
                .read_to_end(&mut layout)
                .map_err(|_| layout_error())?;
            required.push("harw-agent-runner");
            if linux {
                required.extend(["killer", "harw-job-exec", "harw-cloud-files"]);
            }
            match (linux, android, layout.as_slice()) {
                (false, true, b"1 android\n")
                | (true, false, b"1 linux-minimal\n" | b"1 linux-custom\n") => {}
                (true, false, b"1 linux-product\n" | b"1 linux-custom-terminal-command\n") => {
                    required.extend([TERMINAL_LAUNCHER, COMMAND_LAUNCHER]);
                }
                (true, false, b"1 linux-custom-terminal\n") => required.push(TERMINAL_LAUNCHER),
                (true, false, b"1 linux-custom-command\n") => required.push(COMMAND_LAUNCHER),
                _ => return Err(layout_error()),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let core = version.split(['-', '+']).next().unwrap_or(version);
            if compare_versions(core, RELEASE_LAYOUT_CUTOVER).is_some_and(|order| order.is_ge()) {
                return Err(layout_error());
            }
            if linux {
                required.extend(["killer", "harw-job-exec"]);
                optional.push("harw-cloud-files");
            }
            optional.push("harw-agent-runner");
        }
        Err(_) => return Err(layout_error()),
    }

    let mut binaries = Vec::new();
    for binary in required {
        let staged = unpacked.join(binary);
        if !staged.is_file() {
            return Err(format!(
                "{archive} enthält `{binary}` nicht; nichts ersetzt"
            ));
        }
        binaries.push((binary, staged));
    }
    binaries.extend(optional.into_iter().filter_map(|binary| {
        let staged = unpacked.join(binary);
        staged.is_file().then_some((binary, staged))
    }));
    let harw = unpacked.join("harw");
    if !harw.is_file() {
        return Err(format!("{archive} enthält `harw` nicht; nichts ersetzt"));
    }
    // Install the CLI after the helpers it references.
    binaries.push(("harw", harw));
    Ok(binaries)
}

/// Wo die Binaries nach dem Entpacken liegen: `release.yml` packt sie in
/// ein Verzeichnis `harw-<tag>-<target>/` (der Tarball-Name ohne
/// `.tar.gz`); ein flacher Tarball wird ebenso angenommen.
fn unpacked_root(staging: &Path, tarball: &str) -> PathBuf {
    let nested = staging.join(tarball.trim_end_matches(".tar.gz"));
    if nested.is_dir() {
        nested
    } else {
        staging.to_path_buf()
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("{} nicht ausführbar setzbar: {error}", path.display()))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Lässt das neue `harw` sein `install.toml` schreiben (neue Version, Ziel,
/// bisheriges Quellverzeichnis). Ein Fehlschlag ist nur eine Warnung.
fn refresh_install_record(install: &Installation<'_>) {
    let mut command = Command::new(install.bindir.join("harw"));
    if let Some(home) = install.home_override {
        command.arg("--home").arg(home);
    }
    command
        .args(["agent", "install-record", "--bindir"])
        .arg(&install.bindir);
    if let Some(source) = install
        .record
        .as_ref()
        .and_then(|record| record.source_dir.as_ref())
    {
        command.arg("--source-dir").arg(source);
    }
    match command.status() {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("harw: install.toml nicht aktualisiert ({status})"),
        Err(error) => eprintln!("harw: install.toml nicht aktualisiert: {error}"),
    }
}

/// Wie ein Quell-Update abläuft.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SourcePlan {
    /// Git-Checkout: `git pull --ff-only`, dann `make install`.
    Git(PathBuf),
    /// Quellarchiv: `scripts/install.sh` lädt das aktuelle Archiv und baut.
    Installer(PathBuf),
}

impl std::fmt::Display for SourcePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(dir) => write!(f, "git pull + make install in {}", dir.display()),
            Self::Installer(dir) => {
                write!(
                    f,
                    "Quellarchiv neu laden über {}/scripts/install.sh",
                    dir.display()
                )
            }
        }
    }
}

/// Wählt den Weg des Quell-Updates aus `install.toml`.
fn source_plan(record: Option<&InstallRecord>) -> Result<SourcePlan, String> {
    let source = record.and_then(|record| record.source_dir.clone()).ok_or(
        "Keine Release veröffentlicht und kein Quellverzeichnis bekannt \
             (install.toml fehlt). Aus den Quellen mit `make install` installieren.",
    )?;
    if source.join(".git").exists() {
        Ok(SourcePlan::Git(source))
    } else if source.join("scripts/install.sh").is_file() {
        Ok(SourcePlan::Installer(source))
    } else {
        Err(format!(
            "{} ist weder ein Git-Checkout noch enthält es scripts/install.sh",
            source.display()
        ))
    }
}

fn run_source_update(plan: &SourcePlan, bindir: &Path, home: &Path) -> Result<(), String> {
    match plan {
        SourcePlan::Git(dir) => {
            run_step(
                Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(["pull", "--ff-only"]),
            )?;
            run_step(
                Command::new("make")
                    .arg("-C")
                    .arg(dir)
                    .arg("install")
                    .arg(format!("BINDIR={}", bindir.display()))
                    .env("HARW_HOME", home),
            )
        }
        SourcePlan::Installer(dir) => run_step(
            Command::new("bash")
                .arg(dir.join("scripts/install.sh"))
                .env("HARW_INSTALL_DIR", bindir)
                .env("HARW_HOME", home),
        ),
    }
}

fn run_step(command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|error| format!("{command:?} nicht ausführbar: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} fehlgeschlagen ({status})"))
    }
}

/// Staging-Verzeichnis neben den Binaries; wird beim Verlassen entfernt,
/// solange `keep` es nicht freigibt.
struct Staging {
    path: PathBuf,
    remove: bool,
}

impl Staging {
    fn create(bindir: &Path) -> Result<Self, String> {
        // Ein vorhandenes Verzeichnis kann aus einem gescheiterten Tausch die
        // einzige Kopie einer Datei enthalten: nie leeren, sondern ausweichen.
        for attempt in 0..100 {
            let path = bindir.join(format!(".harw-update-{}-{attempt}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path, remove: true }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(format!("{} nicht anlegbar: {error}", path.display()));
                }
            }
        }
        Err(format!(
            "{} enthält zu viele alte `.harw-update-*`-Verzeichnisse",
            bindir.display()
        ))
    }

    /// Lässt das Verzeichnis liegen und nennt es.
    fn keep(mut self) -> PathBuf {
        self.remove = false;
        self.path.clone()
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.remove
            && let Err(error) = remove_staging(&self.path)
        {
            // Nur der Name: der Pfad liegt meist unter dem Home der Nutzerin.
            let name = self.path.file_name().unwrap_or_default().to_string_lossy();
            tracing::warn!(%error, staging = %name, "update.staging.not_removed");
        }
    }
}

/// Entfernt ein Staging-Verzeichnis; ein schon fehlendes ist kein Fehler.
fn remove_staging(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const TARGET: &str = "x86_64-unknown-linux-gnu";

    fn record(source_dir: Option<PathBuf>, bindir: Option<PathBuf>) -> InstallRecord {
        InstallRecord::new(source_dir, bindir)
    }

    #[test]
    fn product_layout_validates_before_replacement_and_backs_up_launchers() -> TestResult {
        let stage = tempfile::tempdir()?;
        let dest = tempfile::tempdir()?;
        let target = "x86_64-unknown-linux-gnu";
        let name = "test release";
        for binary in [
            "harw",
            "killer",
            "harw-job-exec",
            "harw-cloud-files",
            "harw-agent-runner",
        ] {
            std::fs::write(stage.path().join(binary), b"new")?;
        }
        assert!(release_binaries(stage.path(), name, target, "0.11.0").is_err());
        assert!(release_binaries(stage.path(), name, target, "0.10.0").is_ok());

        std::fs::write(stage.path().join(RELEASE_LAYOUT), b"1 linux-minimal\n")?;
        let minimal = release_binaries(stage.path(), name, target, "0.11.0")?;
        assert!(
            minimal
                .iter()
                .all(|(binary, _)| !binary.ends_with("-launcher"))
        );

        std::fs::write(stage.path().join(RELEASE_LAYOUT), b"1 linux-product\n")?;
        assert!(release_binaries(stage.path(), name, target, "0.10.0").is_err());
        for launcher in [TERMINAL_LAUNCHER, COMMAND_LAUNCHER] {
            std::fs::write(stage.path().join(launcher), b"new")?;
            std::fs::write(dest.path().join(launcher), b"previous")?;
        }
        let binaries = release_binaries(stage.path(), name, target, "0.11.0")?;
        swap::replace_set(dest.path(), Staging::create(dest.path())?, &binaries)?;
        for launcher in [TERMINAL_LAUNCHER, COMMAND_LAUNCHER] {
            assert_eq!(std::fs::read(dest.path().join(launcher))?, b"new");
            let old = dest.path().join(format!("{launcher}.old"));
            assert_eq!(std::fs::read(&old)?, b"previous");
        }
        Ok(())
    }

    #[test]
    fn android_layout_consumes_only_android_binaries() -> TestResult {
        let stage = tempfile::tempdir()?;
        let target = "aarch64-linux-android";
        for binary in ["harw", "harw-agent-runner", TERMINAL_LAUNCHER] {
            std::fs::write(stage.path().join(binary), b"new")?;
        }
        std::fs::write(stage.path().join(RELEASE_LAYOUT), b"1 linux-minimal\n")?;
        assert!(release_binaries(stage.path(), "android test", target, "0.11.0").is_err());
        std::fs::write(stage.path().join(RELEASE_LAYOUT), b"1 android\n")?;
        let binaries = release_binaries(stage.path(), "android test", target, "0.11.0")?;
        let names: Vec<_> = binaries.into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["harw-agent-runner", "harw"]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_staged_binaries_become_executable() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let binary = dir.path().join("harw");
        std::fs::write(&binary, b"new")?;
        set_executable(&binary)?;
        assert_eq!(
            std::fs::metadata(&binary)?.permissions().mode() & 0o777,
            0o755
        );
        Ok(())
    }

    #[test]
    fn test_runner_copy_replaces_an_earlier_one() -> TestResult {
        let home = tempfile::tempdir()?;
        let staged = home.path().join("staged");
        for content in ["first", "second"] {
            std::fs::write(&staged, content)?;
            install_runner_copy(home.path(), TARGET, "1.2.3", &staged)?;
        }
        let dir = home.path().join("bin/.runners").join(TARGET).join("1.2.3");
        assert_eq!(std::fs::read(dir.join("harw-agent-runner"))?, b"second");
        assert_eq!(std::fs::read_dir(&dir)?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_a_second_update_is_refused_while_one_runs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let first = lock_bindir(dir.path())?;
        assert!(lock_bindir(dir.path()).is_err());
        drop(first);
        lock_bindir(dir.path())?;
        Ok(())
    }

    #[test]
    fn test_source_plan_prefers_git_then_installer() -> TestResult {
        let git = tempfile::tempdir()?;
        std::fs::create_dir(git.path().join(".git"))?;
        assert_eq!(
            source_plan(Some(&record(Some(git.path().to_path_buf()), None)))?,
            SourcePlan::Git(git.path().to_path_buf())
        );
        let archive = tempfile::tempdir()?;
        std::fs::create_dir(archive.path().join("scripts"))?;
        std::fs::write(archive.path().join("scripts/install.sh"), b"#!/bin/sh\n")?;
        assert_eq!(
            source_plan(Some(&record(Some(archive.path().to_path_buf()), None)))?,
            SourcePlan::Installer(archive.path().to_path_buf())
        );
        let empty = tempfile::tempdir()?;
        assert!(source_plan(Some(&record(Some(empty.path().to_path_buf()), None))).is_err());
        assert!(source_plan(Some(&record(None, None))).is_err());
        assert!(source_plan(None).is_err());
        Ok(())
    }

    #[test]
    fn test_bindir_prefers_install_record_then_current_exe() -> TestResult {
        let from_record = record(None, Some(PathBuf::from("/opt/harw/bin")));
        assert_eq!(
            bindir_for(Some(&from_record), Some(Path::new("/usr/bin/harw")))?,
            PathBuf::from("/opt/harw/bin")
        );
        assert_eq!(
            bindir_for(Some(&record(None, None)), Some(Path::new("/usr/bin/harw")))?,
            PathBuf::from("/usr/bin")
        );
        assert!(bindir_for(None, None).is_err());
        Ok(())
    }

    #[test]
    fn test_recorded_keeps_dismissed_version() -> TestResult {
        let now = jiff::Timestamp::from_second(1_790_000_000)?;
        let previous = VersionInfo {
            latest_version: "0.9.0".to_owned(),
            last_checked_at: now,
            dismissed_version: Some("0.9.0".to_owned()),
            channel: UpdateChannel::Stable,
        };
        let beta = UpdateChannel::Beta;
        let next = recorded(Some(previous), "0.9.1".to_owned(), beta, now);
        assert_eq!(next.latest_version, "0.9.1");
        assert_eq!(next.dismissed_version.as_deref(), Some("0.9.0"));
        assert_eq!(next.channel, beta);
        assert_eq!(
            recorded(None, "0.9.1".to_owned(), beta, now).dismissed_version,
            None
        );
        Ok(())
    }

    /// Serves exactly one HTTP response on a local port and returns its URL.
    fn serve_once(
        status: &'static str,
        body: String,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use std::io::{Read, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/releases/latest", listener.local_addr()?);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Ok(url)
    }

    fn release_body(tag: &str) -> String {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": []
        })
        .to_string()
    }

    /// Prüft gegen einen Endpunkt aus [`RELEASE_API_ENV`] und hält das
    /// Ergebnis fest, wie [`run`].
    fn check(checker: &UpdateChecker, api: &str) -> Result<Check, String> {
        let stable = UpdateChannel::Stable;
        let outcome = query(Some(api), stable, TARGET, Duration::from_secs(10))?;
        record_check(checker, stable, &outcome)?;
        Ok(outcome)
    }

    #[test]
    fn test_check_records_newer_release_as_available() -> TestResult {
        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        let url = serve_once("200 OK", release_body("v99.0.0"))?;
        match check(&checker, &url)? {
            Check::Available(offer) => assert_eq!(offer.version, "99.0.0"),
            other => return Err(format!("expected Available, got {other:?}").into()),
        }
        let info = checker.read()?.ok_or("version.json missing")?;
        assert_eq!(info.latest_version, "99.0.0");
        Ok(())
    }

    #[test]
    fn test_check_reports_older_and_equal_releases() -> TestResult {
        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        let url = serve_once("200 OK", release_body("v0.0.1"))?;
        match check(&checker, &url)? {
            Check::Older(offer) => assert_eq!(offer.version, "0.0.1"),
            other => return Err(format!("expected Older, got {other:?}").into()),
        }
        let url = serve_once("200 OK", release_body(&format!("v{CURRENT_VERSION}")))?;
        assert_eq!(
            check(&checker, &url)?,
            Check::UpToDate(CURRENT_VERSION.to_owned())
        );
        Ok(())
    }

    #[test]
    fn test_check_without_release_records_current_version() -> TestResult {
        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        let url = serve_once("404 Not Found", "{}".to_owned())?;
        assert_eq!(check(&checker, &url)?, Check::NoRelease);
        let info = checker.read()?.ok_or("version.json missing")?;
        assert_eq!(info.latest_version, CURRENT_VERSION);
        Ok(())
    }

    #[test]
    fn test_check_failure_leaves_version_state_unchanged() -> TestResult {
        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        let url = serve_once("500 Internal Server Error", "{}".to_owned())?;
        assert!(check(&checker, &url).is_err());
        assert!(checker.read()?.is_none());
        Ok(())
    }

    #[test]
    fn test_a_configured_mirror_never_serves_beta() -> TestResult {
        let url = serve_once("200 OK", release_body("v99.0.0"))?;
        let beta = query(
            Some(&url),
            UpdateChannel::Beta,
            TARGET,
            Duration::from_secs(10),
        );
        assert!(beta.is_err_and(|error| error.contains("stable")));
        Ok(())
    }

    #[test]
    fn test_feed_requests_refuse_http_and_oversized_answers_stop() -> TestResult {
        let timeout = Duration::from_secs(10);
        let url = serve_once("200 OK", "{}".to_owned())?;
        assert!(matches!(
            http_get(&url, Endpoint::Feed, timeout, 100),
            Err(HttpError::Unreachable(_))
        ));
        assert_eq!(
            http_get(&url, Endpoint::Github, timeout, 2),
            Ok(Some(b"{}".to_vec()))
        );
        let url = serve_once("200 OK", "{} ".to_owned())?;
        assert!(matches!(
            http_get(&url, Endpoint::Github, timeout, 2),
            Err(HttpError::TooLarge(_))
        ));
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn test_recorded_state_is_observed_without_a_claim_it_cannot_support() -> TestResult {
        use UpdateObservation as Seen;

        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        let now = jiff::Timestamp::from_second(1_790_000_000)?;
        let observe = || observe_recorded(home.path(), now);
        assert_eq!(observe(), Seen::NotChecked);
        let (stable, beta) = (UpdateChannel::Stable, UpdateChannel::Beta);
        let (own, newer) = (CURRENT_VERSION, "99.0.0");
        let old = DEFAULT_TTL_SECS + 1;
        let available = Seen::Available(newer.to_owned());
        for (latest, age, dismissed, channel, expected) in [
            (own, 60, None, stable, Seen::Current),
            ("0.0.1", 60, None, stable, Seen::Current),
            (own, old, None, stable, Seen::Stale),
            (own, -60, None, stable, Seen::Unreadable),
            (newer, 60, None, beta, Seen::OtherChannel),
            (newer, 60, Some(newer), stable, Seen::Dismissed),
            (newer, old, Some("98.0.0"), stable, available),
            ("latest", 60, None, stable, Seen::Unreadable),
        ] {
            checker.write(&VersionInfo {
                latest_version: latest.to_owned(),
                last_checked_at: jiff::Timestamp::from_second(now.as_second() - age)?,
                dismissed_version: dismissed.map(str::to_owned),
                channel,
            })?;
            assert_eq!(observe(), expected, "{latest} {age}");
        }
        std::fs::write(home.path().join("version.json"), b"{}")?;
        assert_eq!(observe(), Seen::Unreadable);
        std::fs::remove_file(home.path().join("version.json"))?;
        std::fs::write(home.path().join("update-channel"), b"nightly")?;
        assert_eq!(observe(), Seen::Unreadable);
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "onion"))]
    #[test]
    fn test_online_observation_is_one_request_without_side_effects() -> TestResult {
        use UpdateObservation as Seen;

        let home = tempfile::tempdir()?;
        let checker = UpdateChecker::new(home.path());
        checker.write(&VersionInfo {
            latest_version: CURRENT_VERSION.to_owned(),
            last_checked_at: jiff::Timestamp::now(),
            dismissed_version: Some("98.0.0".to_owned()),
            channel: UpdateChannel::Stable,
        })?;
        let state = home.path().join("version.json");
        let before = std::fs::read(&state)?;
        let current = release_body(&format!("v{CURRENT_VERSION}"));
        // Folgte die Prüfung der Umleitung, fände sie hier eine neuere Version.
        let elsewhere = serve_once("200 OK", release_body("v99.0.0"))?;
        let moved: &'static str = format!("302 Found\r\nLocation: {elsewhere}").leak();
        let newer = Seen::Available("99.0.0".to_owned());
        for (status, body, expected) in [
            ("200 OK", release_body("v99.0.0"), newer),
            ("200 OK", release_body("v98.0.0"), Seen::Dismissed),
            ("200 OK", current, Seen::Current),
            ("200 OK", "{}".to_owned(), Seen::Failed),
            ("404 Not Found", "{}".to_owned(), Seen::Failed),
            ("500 Error", "{}".to_owned(), Seen::Failed),
            (moved, String::new(), Seen::Failed),
        ] {
            let url = serve_once(status, body)?;
            let seen = observe_online(home.path(), Some(&url));
            assert_eq!(seen, expected, "{status}");
        }

        let url = serve_once("200 OK", release_body("v99.0.0"))?;
        let named = url.replace("http://", "http://user:secret@");
        assert_eq!(observe_online(home.path(), Some(&named)), Seen::Failed);
        // Der Endpunkt liefert nur stable und wird für beta nicht gefragt.
        checker.write_channel(UpdateChannel::Beta)?;
        assert_eq!(observe_online(home.path(), Some(&url)), Seen::Failed);
        assert_eq!(std::fs::read(&state)?, before);
        // Keiner der beiden Aufrufe hat die eine Antwort verbraucht.
        assert!(matches!(
            http_get(&url, Endpoint::Github, OBSERVATION_TIMEOUT, 4096),
            Ok(Some(_))
        ));
        Ok(())
    }

    fn manifest(channel: &str, version: &str) -> Vec<u8> {
        serde_json::json!({
            "schema": 1,
            "channel": channel,
            "version": version,
            "tag": format!("v{version}"),
            "notes": "",
            "artifacts": [{
                "target": TARGET,
                "url": format!("{CHANNEL_FEED}/cli/harw.tar.gz"),
                "sha256": "0".repeat(64),
                "size": 1
            }]
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn test_only_stable_falls_back_to_github() -> TestResult {
        let decide = |reply, channel, target| {
            read_feed(reply, channel, target).and_then(|answer| after_feed(answer, channel, target))
        };
        let unreachable = || Err(HttpError::Unreachable("offline".to_owned()));
        let (stable, beta) = (UpdateChannel::Stable, UpdateChannel::Beta);
        let missing = "riscv64-unknown-linux-gnu";

        assert_eq!(decide(Ok(None), stable, TARGET)?, None);
        assert_eq!(decide(unreachable(), stable, TARGET)?, None);
        let body = manifest("stable", "99.0.0");
        assert_eq!(decide(Ok(Some(body)), stable, missing)?, None);

        // Beta ohne Veröffentlichung ist nie `NoRelease`, also nie ein
        // Quell-Update.
        assert_eq!(decide(Ok(None), beta, TARGET)?, Some(Check::NoBeta));
        assert!(decide(unreachable(), beta, TARGET).is_err());
        let body = manifest("beta", "99.0.0-beta.1");
        assert!(decide(Ok(Some(body)), beta, missing).is_err_and(|error| error.contains(missing)));

        for (channel, version) in [(stable, "99.0.0"), (beta, "99.0.0-beta.1")] {
            let body = manifest(channel.as_str(), version);
            assert!(matches!(
                decide(Ok(Some(body)), channel, TARGET)?,
                Some(Check::Available(Offer {
                    source: Source::Feed(_),
                    ..
                }))
            ));
            // Ein ungültiges Manifest ist kein Anlass für den Ersatzweg.
            assert!(decide(Ok(Some(b"{}".to_vec())), channel, TARGET).is_err());
            let too_large = Err(HttpError::TooLarge("groß".to_owned()));
            assert!(decide(too_large, channel, TARGET).is_err());
        }
        Ok(())
    }

    #[test]
    fn test_channel_choice_and_downgrade_rule() -> TestResult {
        let (stable, beta) = (UpdateChannel::Stable, UpdateChannel::Beta);
        let invalid = || Err("unbekannter Update-Kanal".to_owned());
        assert_eq!(select_channel(None, Ok(beta))?, (beta, false));
        assert_eq!(
            select_channel(Some(ChannelArg::Stable), Ok(beta))?,
            (stable, true)
        );
        assert_eq!(
            select_channel(Some(ChannelArg::Beta), Ok(beta))?,
            (beta, false)
        );
        assert!(select_channel(None, invalid()).is_err());
        assert_eq!(
            select_channel(Some(ChannelArg::Stable), invalid())?,
            (stable, true)
        );

        for (channel, yes, changed, allowed) in [
            (None, false, false, false),
            (None, true, false, false),
            (Some(ChannelArg::Stable), false, false, true),
            (Some(ChannelArg::Stable), false, true, true),
            (Some(ChannelArg::Stable), true, true, true),
            // Ein wiederholter Lauf ohne Rückfrage geht nicht zurück.
            (Some(ChannelArg::Stable), true, false, false),
        ] {
            let args = UpdateArgs {
                channel,
                yes,
                ..UpdateArgs::default()
            };
            assert_eq!(
                downgrade_allowed(args, changed),
                allowed,
                "{args:?} {changed}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_flags_that_exclude_each_other() {
        use clap::Parser as _;

        let parses = |flags: &[&str]| {
            let line = ["harw", "update"].iter().chain(flags);
            crate::cli::Cli::try_parse_from(line).is_ok()
        };
        for flags in [
            &["--check", "--channel", "beta"][..],
            &["--channel", "stable", "--yes", "--restart"],
            &["--rollback", "--yes", "--restart"],
            &["--dismiss"],
        ] {
            assert!(parses(flags), "{flags:?}");
        }
        for flags in [
            &["--check", "--yes"][..],
            &["--check", "--restart"],
            &["--check", "--rollback"],
            &["--check", "--dismiss"],
            &["--dismiss", "--yes"],
            &["--dismiss", "--channel", "beta"],
            &["--dismiss", "--restart"],
            &["--dismiss", "--rollback"],
            &["--rollback", "--channel", "beta"],
            &["--channel", "nightly"],
        ] {
            assert!(!parses(flags), "{flags:?}");
        }
    }

    #[test]
    fn test_notes_are_shown_without_control_characters_and_capped() {
        assert_eq!(shown_notes("a\u{1b}[31mb\r\nc\u{7}\n"), "a[31mb\nc");
        let long = "ä".repeat(MAX_NOTES_CHARS + 1);
        assert_eq!(shown_notes(&long).chars().count(), MAX_NOTES_CHARS);
    }

    #[test]
    fn test_unpacked_root_prefers_release_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let name = "harw-v0.9.0-x86_64-unknown-linux-gnu.tar.gz";
        assert_eq!(unpacked_root(dir.path(), name), dir.path());
        let nested = dir.path().join("harw-v0.9.0-x86_64-unknown-linux-gnu");
        std::fs::create_dir(&nested)?;
        assert_eq!(unpacked_root(dir.path(), name), nested);
        Ok(())
    }

    #[test]
    fn test_staging_is_removed_on_drop() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = {
            let staging = Staging::create(dir.path())?;
            std::fs::write(staging.path().join("x"), b"x")?;
            staging.path().to_path_buf()
        };
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn test_remove_staging_reports_what_it_cannot_remove() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("staging");
        remove_staging(&path)?;
        std::fs::create_dir(&path)?;
        std::fs::write(path.join("x"), b"x")?;
        remove_staging(&path)?;
        assert!(!path.exists());
        std::fs::write(&path, b"x")?;
        assert!(remove_staging(&path).is_err());
        Ok(())
    }

    #[test]
    fn test_staging_never_empties_a_kept_directory() -> TestResult {
        let dir = tempfile::tempdir()?;
        let staging = Staging::create(dir.path())?;
        std::fs::write(staging.path().join("x"), b"x")?;
        let kept = staging.keep();
        let next = Staging::create(dir.path())?;
        assert_ne!(next.path(), kept);
        assert_eq!(std::fs::read(kept.join("x"))?, b"x");
        Ok(())
    }
}
