//! Explicit local Owner actions. Free text is read from bounded stdin before
//! entering the authority transaction. No note text is parsed as a schedule.

use std::{
    io::{IsTerminal as _, Read},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use harw_knowledge::{
    error::KnowledgeError,
    workbench::{
        MAX_NOTE_BYTES,
        assistant::{
            Author, NoteChange, NoteContent, NoteReceipt, NoteRef,
            link::{LinkEdit, Target as LinkTarget},
            valid_id, valid_text,
        },
        topic::TopicContent,
    },
};
use harw_memory::{
    facts::redact,
    routing::federation::{RecordSelector, WorkRecordRef},
};
use harw_ops::workbench::agenda::{
    Action, Agenda, Binding, Control, Entry, LinkChoice, MAX_ACTIVE, MAX_WAKES_PER_DAY,
    MAX_WEB_BYTES, MAX_WEB_PER_DAY, MemoryPick, Notification, Observation, Plan, Question,
    RunRefusal, SetupScope, Status, WEB_TIMEOUT_SECS,
};
use harw_protocol::uia::{
    AssistantOwnerWorkReference, AssistantWatchSource, AssistantWatchStatus,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
use harw_session_host::{
    HostError, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, WorkId};
use jiff::{Span, Timestamp};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::Target,
    personal_uia_memory::{valid_fact_name, with_term},
    personal_uia_outreach::withdraw_reminder,
    personal_uia_provision::INVALID_CONFIRMATION,
};

use super::{
    Owner, Session, denied, digest, jobs,
    links::{self, Sight},
    planning, research, scheduler,
    store::{MAX_DEVICES, State},
    unavailable, wake, with_owner,
};

mod recurrence;
use recurrence::{Calendar, DEFAULT_JITTER_SECS, Quiet, Repeat, planned_runs};

#[derive(Args, Debug)]
pub struct NotebookArgs {
    /// Freigeschaltetes Owner-Gerät mit approve.
    #[arg(long)]
    pub(super) device: String,
    /// Exakte persönliche UIA des aktiven Profils.
    #[arg(long)]
    pub(super) instance: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug)]
struct Edit {
    /// Stabile ID (1 bis 80 ASCII-Buchstaben, Ziffern, Bindestrich oder Unterstrich).
    #[arg(long)]
    id: String,
    /// Vollständiges JSON-Objekt mit title, text, tags und checklist statt reinem UTF-8-Text.
    #[arg(long)]
    structured: bool,
}

#[derive(Args, Debug)]
struct Exact {
    #[arg(long)]
    id: String,
    /// Erwartete Revision aus show bzw. scheduled.
    #[arg(long)]
    revision: u64,
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq, Debug)]
enum Linked {
    /// Beendet alle noch laufenden Termine dieser Notiz.
    Cancel,
    /// Behält sie mit dem geprüften Text bis zu ihrem Ende, auch wenn die Notiz gelöscht wird.
    Detach,
}

impl From<Linked> for LinkChoice {
    fn from(value: Linked) -> Self {
        match value {
            Linked::Cancel => Self::Cancel,
            Linked::Detach => Self::Detach,
        }
    }
}

#[derive(Args, Debug)]
struct Links {
    /// Entscheidung für verknüpfte Termine. Ohne sie wird eine Notiz mit laufenden Terminen nicht
    /// geändert und die Termine werden aufgelistet.
    #[arg(long, value_enum)]
    linked: Option<Linked>,
}

impl Links {
    fn choice(self) -> Option<LinkChoice> {
        self.linked.map(LinkChoice::from)
    }
}

// Genau ein Ziel. Kein Doc-Kommentar, er würde die Hilfe des Befehls ersetzen.
#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
struct LinkTo {
    /// Eine andere Notiz.
    #[arg(long, value_name = "ID")]
    note: Option<String>,
    /// Gespeicherter Fakt.
    #[arg(long, value_name = "SPACE/FACT")]
    memory: Option<String>,
    /// Job des aktiven Profils.
    #[arg(long, value_name = "ID")]
    job: Option<String>,
    /// Aktives Ziel des mit planning freigegebenen Projekts.
    #[arg(long)]
    goal: bool,
    /// Aufgabe des aktiven Plans im freigegebenen Projekt.
    #[arg(long, value_name = "ID")]
    task: Option<String>,
    /// Gemessener Lauf eines eigenen Termins.
    #[arg(long, value_name = "SCHEDULE/RUN")]
    evidence: Option<String>,
}

#[derive(Args, Debug)]
struct Schedule {
    /// Eindeutige Termin-ID. Wiederholung desselben Auftrags legt keinen zweiten Termin an.
    #[arg(long)]
    id: String,
    /// Exakte aktive Notiz als Quelle.
    #[arg(long)]
    note: String,
    #[arg(long)]
    revision: u64,
    /// Absoluter Zeitpunkt mit UTC-Offset (RFC 3339). Mit --every der früheste Beginn: Der erste
    /// Lauf ist der erste passende Termin ab diesem Zeitpunkt.
    #[arg(long)]
    due_at: String,
    /// IANA-Zeitzone für die Anzeige. Eine Kalenderregel mit --every und eine Erinnerungsserie
    /// behalten darin die lokale Uhrzeit, --every-seconds bleibt ein fester Sekundenabstand.
    #[arg(long, visible_alias = "timezone", default_value = "UTC")]
    time_zone: String,
    /// Ausschließliche Freigabegrenze (RFC 3339), spätestens zum Ende der Gerätefreigabe.
    #[arg(long)]
    expires_at: String,
    /// Bestätigung der Vorschau mit unveränderten Parametern.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(clap::ValueEnum, Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Access {
    Off,
    Read,
    Edit,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Gibt genau die im geprüften Projekt ausgewählten Ziel- und Planrevisionen frei.
    Planning(super::planning::Args),
    /// Gibt einmalige Erinnerungen und eingeschränkte Terminsteuerung für dieses Gerät frei.
    Scheduling(super::scheduling::Args),
    /// Gibt Notizen und eigene Terminübersichten gesondert für dieses Owner-Gerät frei.
    Share {
        /// Ohne Auswahl nur den aktuellen Freigabestand anzeigen.
        #[arg(long, value_enum)]
        access: Option<Access>,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Verwaltet Forschungsthemen mit Fragen, konkurrierenden Erklärungen und Belegen.
    Topic(super::topics::Args),
    /// Lesende Beobachtungen anlegen, anzeigen und entfernen.
    Watch(super::watches::Args),
    /// Einzelne Entscheidungen nach einem Ereignis einer Beobachtung ein- und ausschalten.
    Decisions(super::wake::Args),
    /// Einmalige, ausdrücklich geprüfte Diagnose eines freigegebenen Endpunkts.
    Diagnose(super::diagnosis::Args),
    /// Prüft oder erteilt dem ausgewählten Owner-Gerät Zugriff auf dieses Notizbuch.
    Enable {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Entzieht den Notizbuchzugriff und beendet künftige Termine dieses Gerätes.
    Disable {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Speichert genau eine neue Notiz aus stdin, ohne einen Termin anzulegen.
    Create(Edit),
    /// Ersetzt den vollständigen Inhalt einschließlich Titel, Tags und Liste aus stdin.
    Edit {
        #[command(flatten)]
        edit: Edit,
        #[arg(long)]
        revision: u64,
        #[command(flatten)]
        links: Links,
    },
    /// Zeigt aktuelle Notizen, angeheftete zuerst. Keine archivierten Notizen ohne --archived.
    List {
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        archived: bool,
    },
    /// Zeigt oder exportiert eine Notiz und die verknüpften Termin-IDs.
    Show {
        #[arg(long)]
        id: String,
        #[arg(long)]
        history: bool,
    },
    /// Markiert einen Listeneintrag (beginnend mit 1) als erledigt.
    Check {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        item: usize,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Heftet die Notiz an oder löst sie mit --undo.
    Pin {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Archiviert die Notiz oder öffnet sie mit --undo. Beendete Termine bleiben gesperrt.
    Archive {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        undo: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Verknüpft eine Notiz mit genau einem Ziel. Ein Recht auf das Ziel entsteht dadurch nicht.
    ///
    /// Dasselbe Ziel noch einmal anzugeben bestätigt seinen aktuellen Stand.
    Link {
        #[command(flatten)]
        exact: Exact,
        #[command(flatten)]
        to: LinkTo,
        /// Die Notiz beruht auf dieser Notiz, diesem Fakt oder Beleg. Wird die Quelle entfernt,
        /// enden die Termine der Notiz.
        #[arg(long, conflicts_with = "topic")]
        source: bool,
        /// --id und --revision bezeichnen ein Forschungsthema.
        #[arg(long, conflicts_with = "linked")]
        topic: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Löst eine Verknüpfung. Das Ziel bleibt unverändert.
    Unlink {
        #[command(flatten)]
        exact: Exact,
        /// Position aus related oder show, beginnend mit 1.
        #[arg(long)]
        item: usize,
        /// --id und --revision bezeichnen ein Forschungsthema.
        #[arg(long, conflicts_with = "linked")]
        topic: bool,
        #[command(flatten)]
        links: Links,
    },
    /// Zeigt die Verknüpfungen eines Eintrags und welche Einträge auf ihn verweisen.
    Related {
        #[arg(long)]
        id: String,
        /// --id bezeichnet ein Forschungsthema.
        #[arg(long)]
        topic: bool,
    },
    /// Speichert den Text der Notiz nach Prüfung als neuen Fakt und verknüpft beide.
    ///
    /// Benötigt das übliche Schreibziel und Schreibrecht des Speichers. Die Notiz bleibt erhalten.
    Remember {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        space: String,
        /// Name des neuen Fakts.
        #[arg(long)]
        fact: String,
        #[arg(long)]
        confirm: Option<String>,
        #[command(flatten)]
        links: Links,
    },
    /// Legt aus der Notiz nach Prüfung eine Aufgabe im freigegebenen Plan an und verknüpft beide.
    ///
    /// Benötigt eine Planning-Freigabe mit --plan und --access edit. Die Aufgabe ist ein Entwurf
    /// und startet nichts. Die Notiz bleibt erhalten.
    Task {
        #[command(flatten)]
        exact: Exact,
        /// Text der Aufgabe. Standard ist der Titel, sonst der Text der Notiz.
        #[arg(long, value_name = "TEXT")]
        objective: Option<String>,
        #[arg(long)]
        confirm: Option<String>,
        #[command(flatten)]
        links: Links,
    },
    /// Löscht alle Textrevisionen. Frühere Inbox-Kopien separat zurückziehen.
    ///
    /// Laufende Termine der Notiz benötigen --linked. Mit detach behält ein Termin den geprüften
    /// Text bis zu seinem Ende.
    Delete {
        #[command(flatten)]
        exact: Exact,
        #[command(flatten)]
        links: Links,
    },
    /// Prüft oder bestätigt eine Erinnerung mit dem Text der angegebenen Notiz.
    ///
    /// Einmalig zum Zeitpunkt --due-at oder mit --every als ein fortlaufender Termin zur gleichen
    /// Ortszeit. Verpasste Termine werden zu einer Erinnerung zusammengefasst.
    Remind {
        #[command(flatten)]
        schedule: Schedule,
        #[command(flatten)]
        repeat: Repeat,
    },
    /// Prüft oder bestätigt eine begrenzte Erinnerungsserie zur gleichen Ortszeit.
    ///
    /// --due-at ist der erste Termin, --expires-at das ausschließliche Ende des letzten.
    /// Ein verpasster Termin verfällt, sobald der nächste fällig ist. Ein einziger fortlaufender
    /// Termin mit Kalenderregel entsteht mit remind --every.
    RemindSeries {
        #[command(flatten)]
        schedule: Schedule,
        /// Abstand der Termine in Kalendertagen (1 bis 90).
        #[arg(long)]
        every_days: u16,
        /// Anzahl der Termine (2 bis 30).
        #[arg(long)]
        count: u8,
    },
    /// Beendet nach Prüfung alle noch offenen Termine einer Erinnerungsserie.
    CancelSeries {
        /// ID der Serie ohne die angehängte Terminnummer.
        #[arg(long)]
        id: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Genau einen Jahrestag der Persona mit einer eigenen Notiz vormerken.
    Anniversary {
        #[command(flatten)]
        schedule: Schedule,
        /// Beginn der täglichen Ruhezeit in der Persona-Zeitzone.
        #[arg(long, default_value = "22:00")]
        quiet_from: String,
        /// Ende der täglichen Ruhezeit in der Persona-Zeitzone.
        #[arg(long, default_value = "08:00")]
        quiet_until: String,
    },
    /// Prüft den lokalen Einrichtungsstand eines bereits übergebenen Belegs ohne Reparaturen, ohne
    /// --online-update-check auch ohne Netzwerk.
    SetupHealth {
        #[command(flatten)]
        schedule: Schedule,
        /// Bereits übergebener Bootstrap-Beleg.
        #[arg(long)]
        source_receipt: String,
        #[arg(long)]
        every_seconds: u32,
        #[arg(long)]
        max_runs: u16,
        #[arg(long)]
        notify_changes: bool,
        /// Zusätzlich Gateway-Dienst, lokalen Zugang, bekannte Updates, ablaufende Freigaben,
        /// Onion-Identität, Abweichung von der jetzigen Konfiguration und offene
        /// Einrichtungsschritte nur lesend prüfen.
        #[arg(long)]
        extended: bool,
        /// Dabei je Lauf mit genau einer Anfrage ohne Zugangsdaten nach einer neuen Version fragen.
        /// Sonst zählt nur das gespeicherte Ergebnis der letzten Update-Prüfung.
        #[arg(long, requires = "extended")]
        online_update_check: bool,
        #[command(flatten)]
        quiet: Quiet,
    },
    /// Prüft eine öffentliche HTTPS-Quelle einmal aus einem bestätigten Gespräch oder wiederholt.
    Research {
        #[command(flatten)]
        schedule: Schedule,
        /// Gesprächsbeleg aus send --export für genau einen Abruf. Bei Vorschau und Bestätigung die
        /// unveränderte eigene Nachricht über stdin übergeben. Sie bleibt lokal.
        // clap skips `requires` for an argument that conflicts with a present one. Every option of
        // the other forms is therefore named here, otherwise it would be dropped silently.
        #[arg(long, conflicts_with_all = [
            "every", "at", "until", "count", "jitter_seconds", "quiet_from", "quiet_until",
            "no_quiet_hours", "every_seconds", "max_runs", "notify_changes",
        ])]
        source: Option<PathBuf>,
        /// Öffentliche HTTPS-URL ohne Zugangsdaten, Query, Fragment oder Weiterleitung.
        #[arg(long)]
        url: String,
        /// Lokaler Suchbegriff, der nie an die Quelle übertragen wird.
        #[arg(long)]
        term: String,
        /// Fester Abstand in Sekunden. Für feste Ortszeiten stattdessen --every verwenden.
        #[arg(
            long,
            required_unless_present_any = ["source", "every"],
            conflicts_with_all = ["every", "at", "until", "count", "jitter_seconds", "no_quiet_hours"]
        )]
        every_seconds: Option<u32>,
        /// Anzahl der Prüfungen mit festem Abstand. Mit --every gilt --count oder --until.
        #[arg(long, required_unless_present_any = ["source", "every"], conflicts_with = "every")]
        max_runs: Option<u16>,
        /// Nur bei geänderten, neu gefundenen oder weggefallenen Treffern benachrichtigen.
        #[arg(long)]
        notify_changes: bool,
        #[command(flatten)]
        repeat: Repeat,
        /// Obergrenze der Streuung einer Prüfung mit --every in Sekunden (ohne Angabe 300).
        #[arg(long, requires = "every")]
        jitter_seconds: Option<u32>,
        #[command(flatten)]
        quiet: Quiet,
        /// Änderungsmeldungen mit --every sofort zustellen statt außerhalb von 22:00 bis 08:00 Uhr.
        #[arg(long, requires_all = ["every", "notify_changes"], conflicts_with = "quiet_from")]
        no_quiet_hours: bool,
    },
    /// Prüft oder bestätigt einen wiederkehrenden Überblick über neue Ergebnisse.
    ///
    /// Die Notiz nennt den Schwerpunkt. Jeder Lauf stellt dem Modell der UIA höchstens eine Frage
    /// und legt nur dann einen Eintrag in die Inbox, wenn es etwas Neues oder eine neue Lücke gibt.
    /// Benötigt --every.
    Briefing {
        #[command(flatten)]
        schedule: Schedule,
        #[command(flatten)]
        repeat: Repeat,
    },
    /// Lässt das Modell der UIA zu einem Zeitpunkt oder wiederholt über die Frage einer Notiz
    /// nachdenken.
    ///
    /// Ohne Werkzeuge und ohne Netzwerkzugriff. Jeder Lauf stellt höchstens eine Frage an das
    /// Modell und setzt beim letzten Zwischenstand fort.
    Reflect {
        #[command(flatten)]
        schedule: Schedule,
        #[command(flatten)]
        repeat: Repeat,
        /// Forschungsthema, das mit der Frage übergeben wird.
        #[arg(long, value_name = "ID", conflicts_with = "goal_watch")]
        topic: Option<String>,
        /// Eigene Beobachtung eines Ziels. Gefragt wird nur, solange das Ziel blockiert ist.
        #[arg(long, value_name = "ID")]
        goal_watch: Option<String>,
        /// Gespeicherte Erinnerung, bis zu achtmal. Jede benötigt eine eigene Freigabe für
        /// Kontaktaufnahmen, sonst wird sie ausgelassen.
        #[arg(long = "memory", value_name = "SPACE/FACT")]
        memories: Vec<String>,
    },
    /// Prüft oder bestätigt eine Recherche zu einem Forschungsthema über mehrere Quellen.
    ///
    /// Die Notiz enthält die Frage. Eine Website außerhalb der eigenen Liste wird erst nach einer
    /// Entscheidung mit `website` gelesen.
    Survey {
        #[command(flatten)]
        schedule: Schedule,
        #[command(flatten)]
        repeat: Repeat,
        /// Aktives Forschungsthema.
        #[arg(long, value_name = "ID")]
        topic: String,
        /// Nur melden, wenn sich etwas geändert hat.
        #[arg(long)]
        only_changes: bool,
        /// Gespeicherte Erinnerung, bis zu achtmal. Jede benötigt eine eigene Freigabe für
        /// Hintergrundarbeit (work) und geht nur an den Schritt, der die Ergebnisse schreibt.
        #[arg(long = "memory", value_name = "SPACE/FACT")]
        memories: Vec<String>,
        #[command(flatten)]
        quiet: Quiet,
    },
    /// Erlaubt oder verweigert eine Website, auf die eine Themenrecherche wartet.
    Website {
        #[arg(long)]
        id: String,
        #[arg(long)]
        host: String,
        #[arg(long, conflicts_with = "refuse", required_unless_present = "refuse")]
        allow: bool,
        #[arg(long)]
        refuse: bool,
    },
    /// Zeigt Termine, letzte Ergebnisse und die nächste Fälligkeit dieses Gerätes.
    Scheduled,
    /// Zeigt die vollständige Prüfhistorie mit Quellen, Lücken und Vergleichsbelegen.
    History {
        #[arg(long)]
        id: String,
    },
    /// Speichert die belegte Zusammenfassung einer Prüfung als einzelne Arbeitsnotiz.
    SaveResult {
        #[arg(long)]
        id: String,
        #[arg(long)]
        schedule: String,
        #[arg(long)]
        work: String,
    },
    /// Pausiert die künftigen Wiederholungen.
    Pause(Exact),
    /// Setzt einen freigegebenen Termin ohne Nachholserie fort.
    Resume(Exact),
    /// Beendet einen Termin und sperrt einen laufenden Versuch gegen Veröffentlichung.
    Cancel(Exact),
    /// Führt einen gespeicherten Termin jetzt einmal zusätzlich aus.
    ///
    /// Die regulären Zeitpunkte bleiben unverändert. Der Lauf zählt zur genehmigten Anzahl, danach
    /// muss also noch mindestens ein regulärer Lauf übrig sein. Eine Reihe endet dadurch einen
    /// regulären Lauf früher. Ein einmaliger Termin hat keinen weiteren. Ein pausierter Termin
    /// bleibt pausiert.
    RunNow {
        #[command(flatten)]
        exact: Exact,
        /// Eigene Kennung dieses Laufs. Dieselbe Kennung startet nie einen zweiten Lauf. Ohne
        /// Angabe gilt eine Kennung aus der Revision.
        #[arg(long, value_name = "ID")]
        request: Option<String>,
    },
    /// Verschiebt eine noch ausstehende Erinnerung innerhalb der bestätigten Frist.
    Snooze {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        until: String,
    },
    /// Zieht einen bestimmten Inbox-Eintrag zurück. Der Termin selbst bleibt unverändert.
    Withdraw {
        #[arg(long)]
        id: String,
        #[arg(long)]
        work: String,
    },
    /// Verarbeitet ausschließlich bereits fällige, genehmigte Termine. Das Gateway nutzt denselben Pfad.
    RunDue {
        #[arg(long)]
        id: Option<String>,
    },
}

fn id(value: &str) -> Result<WorkId, HostError> {
    let value = WorkId::try_from_str(value).map_err(|_| denied("Ungültige ID."))?;
    if !valid_id(&value) {
        return Err(denied("Ungültige ID."));
    }
    Ok(value)
}

fn instant(value: &str) -> Result<Timestamp, HostError> {
    value
        .parse()
        .map_err(|_| denied("Absoluter RFC-3339-Zeitpunkt mit UTC-Offset erforderlich."))
}

fn read_content(input: impl Read, structured: bool) -> Result<NoteContent, HostError> {
    let limit = if structured {
        MAX_NOTE_BYTES * 4
    } else {
        MAX_NOTE_BYTES
    };
    let mut buffer = Zeroizing::new(Vec::new());
    input.take(limit as u64 + 1).read_to_end(&mut buffer)?;
    if buffer.len() > limit {
        return Err(denied("Die Notiz ist zu groß."));
    }
    let raw = std::str::from_utf8(&buffer).map_err(|_| denied("UTF-8-Notiz erforderlich."))?;
    let content: NoteContent = if structured {
        serde_json::from_str(raw).map_err(|_| denied("Ungültiges Notiz-JSON."))?
    } else {
        NoteContent {
            text: raw.replace("\r\n", "\n"),
            title: None,
            tags: Vec::new(),
            checklist: Vec::new(),
        }
    };
    if std::iter::once(&content.text)
        .chain(content.title.iter())
        .chain(content.tags.iter())
        .chain(content.checklist.iter().map(|item| &item.text))
        .any(|value| redact(value) != *value)
    {
        return Err(denied("Zugangsdaten gehören nicht ins Notizbuch."));
    }
    Ok(content)
}

pub(super) async fn execute(
    home: &Path,
    target: &Target,
    args: NotebookArgs,
) -> Result<Value, HostError> {
    if let Command::Diagnose(request) = &args.command {
        let report = super::diagnosis::run(home, target, request).await?;
        return Ok(
            json!({"version":1,"instance":args.instance,"device":args.device,"result":report,"measurements":crate::personal_uia_metrics::report(target)}),
        );
    }
    if let Command::RunDue { id: selected } = &args.command {
        let selection = selected.as_deref().map(id).transpose()?;
        let results = scheduler::run_due(home, target, None, selection.as_ref()).await?;
        return Ok(json!({"instance": args.instance, "device": args.device, "results": results}));
    }
    let stdin = std::io::stdin();
    if matches!(
        &args.command,
        Command::Research {
            source: Some(_),
            ..
        }
    ) && stdin.is_terminal()
    {
        return Err(denied(
            "Die unveränderte Originalnachricht aus einer privaten Datei über stdin übergeben.",
        ));
    }
    let requested = match &args.command {
        Command::RunNow { exact, .. } => Some(id(&exact.id)?),
        _ => None,
    };
    let mut report = local_command(home, target, args.command, stdin)?;
    // The request is stored first. If this process ends now, the gateway runs
    // it. A repeated command whose run is finished has nothing left to start.
    if let Some(schedule) = requested.filter(|_| report["state"] == "requested") {
        let results = scheduler::run_due(home, target, None, Some(&schedule)).await?;
        report["results"] = json!(results);
    }
    Ok(json!({"version": 1, "instance": args.instance, "device": args.device, "result": report}))
}

#[cfg(test)]
pub(crate) fn fixture(
    home: &Path,
    target: &Target,
    args: NotebookArgs,
    text: &[u8],
) -> Result<Value, HostError> {
    local_command(home, target, args.command, text)
}

fn local_command(
    home: &Path,
    target: &Target,
    command: Command,
    text: impl Read,
) -> Result<Value, HostError> {
    let (input, turn, topic) = match &command {
        Command::Create(edit) | Command::Edit { edit, .. } => {
            (Some(read_content(text, edit.structured)?), None, None)
        }
        Command::Topic(args) if args.reads() => {
            (None, None, Some(super::topics::read_content(text)?))
        }
        Command::Research {
            source: Some(path), ..
        } => {
            let source = crate::personal_uia_cycle::read_source(path)
                .map_err(|_| denied("Ungültiger Gesprächsbeleg."))?;
            let mut original = Zeroizing::new(Vec::new());
            text.take(MAX_ASSISTANT_SUBMIT_TEXT_BYTES as u64 + 1)
                .read_to_end(&mut original)?;
            if original.is_empty()
                || original.len() > MAX_ASSISTANT_SUBMIT_TEXT_BYTES
                || ContentDigest::of(&original) != source.text_digest
            {
                return Err(denied(
                    "Die Originalnachricht stimmt nicht mit dem Gesprächsbeleg überein.",
                ));
            }
            (None, Some(source), None)
        }
        _ => (None, None, None),
    };
    // Reading a source can open the notebook itself.
    let seen = match &command {
        Command::Watch(args) => super::watches::look(home, target, args)?,
        _ => None,
    };
    with_owner(home, target, None, |owner, session| {
        dispatch(owner, session, command, input, turn, topic, seen)
    })
}

/// Bind only the verified origin, never the chat text, to the standing approval.
/// The caller holds the owner, membership, epoch, catalog and exact grant fences.
fn verified_turn(
    owner: &Owner<'_>,
    source: &AssistantOwnerWorkReference,
) -> Result<ContentDigest, HostError> {
    let coordinator = &source.instance.coordinator;
    if source.instance.key != owner.record.instance
        || coordinator.node != owner.record.coordinator_node
        || coordinator.key_fingerprint != owner.record.coordinator_key
        || coordinator.epoch != owner.epoch
        || source.config_revision != owner.record.config_revision
    {
        return Err(HostError::Revoked);
    }
    let transcripts = TranscriptStore::new(&owner.target.instance_dir().join("transcripts"));
    let receipt = read_persistent_uia_completed_receipt(
        owner.catalog,
        owner.record,
        &transcripts,
        owner.target.member(),
        PersonalUiaReceiptRequest {
            client_request_id: &source.client_request_id,
            user_message: &source.user_message,
            assistant_message: &source.assistant_message,
            text_digest: source.text_digest,
        },
    )?;
    digest(&(
        "harw.personal-uia.notebook.research-turn/v1",
        owner.epoch,
        receipt.witness_digest(),
    ))
}

fn dispatch(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    command: Command,
    input: Option<NoteContent>,
    turn: Option<AssistantOwnerWorkReference>,
    topic: Option<TopicContent>,
    seen: Option<super::watches::Sighting>,
) -> Result<Value, HostError> {
    match command {
        Command::Enable { confirm } => return enrollment(owner, session, true, confirm.as_deref()),
        Command::Disable { confirm } => {
            return enrollment(owner, session, false, confirm.as_deref());
        }
        _ => {}
    }
    let binding = owner.enrollment(session)?;
    match command {
        Command::Planning(args) => super::planning::manage(owner, session, &binding, args),
        Command::Scheduling(args) => super::scheduling::manage(owner, session, &binding, args),
        Command::Topic(args) => super::topics::manage(owner, session, &binding, args, topic),
        Command::Watch(args) => {
            super::watches::manage(owner, session, &binding, args, seen.as_ref())
        }
        Command::Decisions(args) => super::wake::manage(owner, session, &binding, args),
        Command::Share { access, confirm } => {
            sharing(owner, session, &binding, access, confirm.as_deref())
        }
        Command::Create(edit) => mutate(
            owner,
            session,
            &edit.id,
            0,
            NoteChange::Create {
                author: Author::Owner,
                content: input.ok_or_else(unavailable)?,
            },
            None,
        ),
        Command::Edit {
            edit,
            revision,
            links,
        } => mutate(
            owner,
            session,
            &edit.id,
            revision,
            NoteChange::Replace {
                content: input.ok_or_else(unavailable)?,
            },
            links.choice(),
        ),
        Command::List { search, archived } => {
            if search
                .as_deref()
                .is_some_and(|query| !valid_text(query, 256, false))
            {
                return Err(denied("Ungültiger Suchbegriff."));
            }
            let notes = session
                .state
                .notes
                .search(search.as_deref().unwrap_or(""), archived);
            let latest = notes
                .into_iter()
                .map(|note| {
                    json!({
                        "id": note.id, "created_at": note.created_at, "current": note.current,
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({"notes": latest}))
        }
        Command::Show { id: name, history } => {
            links::refresh(owner, session)?;
            let key = id(&name)?;
            let note = session.state.notes.get(&key).ok_or(HostError::NotFound)?;
            let linked = session.state.agenda.entries.iter().filter(|row| row.plan.source.id == key)
                .map(|row| json!({"id": row.plan.id, "status": row.status, "kind": kind(&row.plan.action),
                    "next_due": row.regular_due(), "detached": row.detached.as_ref().map(|kept| kept.at),
                    "source_revision": row.plan.source.revision, "this_device": row.binding == binding,
                    "source_forgotten": row.source_forgotten(&session.state.notes)}))
                .collect::<Vec<_>>();
            Ok(json!({
                "id": note.id, "created_at": note.created_at, "current": note.current,
                "history": history.then_some(&note.history), "schedules": linked,
                "links": links::rows(&note.links), "linked_from": linked_from(&session.state, &key),
            }))
        }
        Command::Check {
            exact,
            item,
            undo,
            links,
        } => {
            let index = item
                .checked_sub(1)
                .ok_or_else(|| denied("Listennummern beginnen bei 1."))?;
            mutate(
                owner,
                session,
                &exact.id,
                exact.revision,
                NoteChange::Check { index, done: !undo },
                links.choice(),
            )
        }
        Command::Pin { exact, undo, links } => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Pin { pinned: !undo },
            links.choice(),
        ),
        Command::Archive { exact, undo, links } => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Archive { archived: !undo },
            links.choice(),
        ),
        Command::Link {
            exact,
            to,
            source,
            topic,
            links,
        } => {
            let sight = Sight::owner(owner, &binding);
            let target = link_target(&sight, &session.state, to)?;
            let seen = links::current(&sight, &session.state, &target);
            // Without a visible target only a repeated command is answered.
            let (revision, pin) = seen.as_ref().map_or((0, None), |found| *found);
            let result = if topic {
                let edit = LinkEdit::Set {
                    target,
                    revision,
                    pin,
                };
                link_topic(owner, session, &exact, edit)
            } else {
                let change = NoteChange::Link {
                    target,
                    basis: source,
                    revision,
                    pin,
                };
                let choice = links.choice();
                mutate(owner, session, &exact.id, exact.revision, change, choice)
            };
            match (result, seen) {
                (Err(_), Err(hidden)) => Err(hidden),
                (result, _) => result,
            }
        }
        Command::Unlink {
            exact,
            item,
            topic,
            links,
        } => {
            let index = item
                .checked_sub(1)
                .ok_or_else(|| denied("Listennummern beginnen bei 1."))?;
            if topic {
                return link_topic(owner, session, &exact, LinkEdit::Remove { index });
            }
            mutate(
                owner,
                session,
                &exact.id,
                exact.revision,
                NoteChange::Unlink { index },
                links.choice(),
            )
        }
        Command::Related { id: name, topic } => {
            links::refresh(owner, session)?;
            let key = id(&name)?;
            let notes = &session.state.notes;
            if topic {
                let topic = notes.topics().get(&key).ok_or(HostError::NotFound)?;
                // Nothing can link to a topic, so there is no empty list here.
                return Ok(
                    json!({"id": key, "kind": "topic", "revision": topic.revision,
                    "links": links::rows(&topic.links)}),
                );
            }
            let note = notes
                .get(&key)
                .filter(|note| note.current.content.is_some())
                .ok_or(HostError::NotFound)?;
            Ok(
                json!({"id": key, "kind": "note", "revision": note.current.revision,
                "links": links::rows(&note.links), "linked_from": linked_from(&session.state, &key)}),
            )
        }
        Command::Remember {
            exact,
            space,
            fact,
            confirm,
            links,
        } => {
            let pick = memory_pick(&format!("{space}/{fact}"))?;
            let becomes = Becomes::Fact(pick);
            convert(
                owner,
                session,
                &binding,
                &exact,
                &becomes,
                links.choice(),
                confirm.as_deref(),
            )
        }
        Command::Task {
            exact,
            objective,
            confirm,
            links,
        } => {
            let becomes = Becomes::Task(objective);
            convert(
                owner,
                session,
                &binding,
                &exact,
                &becomes,
                links.choice(),
                confirm.as_deref(),
            )
        }
        Command::Delete { exact, links } => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Delete,
            links.choice(),
        ),
        Command::Remind {
            schedule: input,
            repeat,
        } => {
            // The Owner chose the exact time: no delay and no quiet hours.
            let calendar = Calendar {
                recurrence: repeat.recurrence(&input.time_zone, 0)?,
                quiet_hours: None,
            };
            schedule(owner, session, binding, input, Action::Reminder, calendar)
        }
        Command::RemindSeries {
            schedule: input,
            every_days,
            count,
        } => remind_series(owner, session, binding, input, every_days, count),
        Command::CancelSeries { id, confirm } => {
            cancel_series(owner, session, &binding, &id, confirm.as_deref())
        }
        Command::Anniversary {
            schedule: input,
            quiet_from,
            quiet_until,
        } => {
            let (snapshot, action) = super::calendar::approval(
                owner,
                &input.time_zone,
                instant(&input.due_at)?,
                instant(&input.expires_at)?,
                &quiet_from,
                &quiet_until,
            )?;
            crate::personal_uia_persona::with_current_snapshot(
                owner.dir,
                owner.record,
                &snapshot,
                || schedule(owner, session, binding, input, action, Calendar::default()),
            )
        }
        Command::SetupHealth {
            schedule: input,
            source_receipt,
            every_seconds,
            max_runs,
            notify_changes,
            extended,
            online_update_check,
            quiet,
        } => {
            let receipt = source_receipt
                .parse::<ContentDigest>()
                .map_err(|_| denied("Ungültiger Einrichtungsbeleg."))?;
            if input.note != format!("setup-{receipt}")
                || input.revision != 1
                || session
                    .state
                    .notes
                    .get(&id(&input.note)?)
                    .filter(|note| note.current.author == (Author::Setup { receipt }))
                    .and_then(|note| note.current.content.as_ref())
                    .is_none_or(|content| content.text != super::setup_summary(receipt))
            {
                return Err(denied(
                    "Nur die unveränderte übergebene Einrichtungsnotiz ist zulässig.",
                ));
            }
            let current = crate::setup_cmd::scheduled_health(
                owner.home,
                owner.target.profile_name(),
                receipt,
            )
            .map_err(|_| denied("Lokaler Einrichtungsbeleg nicht verfügbar."))?;
            let scope = if extended {
                // A repeated confirmation stays a replay of the approved plan,
                // even if the configuration changed since.
                let approved =
                    session.state.agenda.find(&id(&input.id)?).and_then(|row| {
                        match &row.plan.action {
                            Action::SetupHealth {
                                receipt: known,
                                scope: Some(scope),
                                ..
                            } if *known == receipt => Some(scope.baseline),
                            _ => None,
                        }
                    });
                Some(SetupScope {
                    baseline: approved.unwrap_or(current.configuration_revision),
                    online_update_check,
                })
            } else {
                None
            };
            let calendar = Calendar {
                recurrence: None,
                quiet_hours: quiet.hours(false)?,
            };
            schedule(
                owner,
                session,
                binding,
                input,
                Action::SetupHealth {
                    receipt,
                    scope,
                    interval_seconds: every_seconds,
                    max_runs,
                    notify_changes,
                },
                calendar,
            )
        }
        Command::Research {
            schedule: input,
            source,
            url,
            term,
            every_seconds,
            max_runs,
            notify_changes,
            repeat,
            jitter_seconds,
            quiet,
            no_quiet_hours,
        } => {
            let recurrence = repeat.recurrence(
                &input.time_zone,
                jitter_seconds.unwrap_or(DEFAULT_JITTER_SECS),
            )?;
            let planned = recurrence
                .as_ref()
                .map(|rule| planned_runs(rule, instant(&input.due_at)?))
                .transpose()?;
            let (source_turn, interval_seconds, max_runs) =
                match (source, turn, every_seconds, max_runs, planned) {
                    (Some(_), Some(reference), None, None, None) if !notify_changes => {
                        (Some(verified_turn(owner, &reference)?), 0, 1)
                    }
                    (None, None, Some(interval), Some(runs), None) => (None, interval, runs),
                    (None, None, None, None, Some(runs)) => (None, 0, runs),
                    _ => return Err(denied("Gesprächsaufträge erlauben genau einen Abruf.")),
                };
            // Only the calendar form has a default night. Older commands with
            // a fixed interval must keep their exact approval bytes.
            let quiet_hours =
                quiet.hours(notify_changes && recurrence.is_some() && !no_quiet_hours)?;
            let url = research::authorize(owner.home, owner.target.profile_name(), &url).map_err(
                |_| {
                    denied("Die öffentliche HTTPS-Quelle ist für researcher-web nicht freigegeben.")
                },
            )?;
            if redact(&term) != term {
                return Err(denied("Keine Zugangsdaten als Suchbegriff verwenden."));
            }
            schedule(
                owner,
                session,
                binding,
                input,
                Action::Research {
                    url: url.as_url().to_string(),
                    term,
                    source_turn,
                    interval_seconds,
                    max_runs,
                    notify_changes,
                },
                Calendar {
                    recurrence,
                    quiet_hours,
                },
            )
        }
        Command::Briefing {
            schedule: input,
            repeat,
        } => {
            let calendar = briefing_calendar(&repeat, &input.time_zone)?;
            without_credentials(session, &input)?;
            let processor = wake::route(owner.home, owner.target.profile_name(), owner.record)?;
            let action = Action::Briefing { processor };
            schedule(owner, session, binding, input, action, calendar)
        }
        Command::Reflect {
            schedule: input,
            repeat,
            topic,
            goal_watch,
            memories,
        } => {
            let calendar = Calendar {
                recurrence: repeat.recurrence(&input.time_zone, 0)?,
                quiet_hours: None,
            };
            without_credentials(session, &input)?;
            let action = Action::Reflect {
                about: question(
                    &session.state,
                    &binding,
                    topic.as_deref(),
                    goal_watch.as_deref(),
                )?,
                memories: memories
                    .iter()
                    .map(|name| memory_pick(name))
                    .collect::<Result<_, _>>()?,
                processor: wake::route(owner.home, owner.target.profile_name(), owner.record)?,
            };
            schedule(owner, session, binding, input, action, calendar)
        }
        Command::Survey {
            schedule: input,
            repeat,
            topic,
            only_changes,
            memories,
            quiet,
        } => {
            let calendar = Calendar {
                recurrence: repeat.recurrence(&input.time_zone, 0)?,
                quiet_hours: quiet.hours(false)?,
            };
            without_credentials(session, &input)?;
            let records = selectors(&memories)?;
            let action = research::pipeline::action(owner, id(&topic)?, only_changes, &records)?;
            schedule(owner, session, binding, input, action, calendar)
        }
        Command::Website {
            id: name,
            host,
            allow,
            refuse: _,
        } => {
            owned(session, &binding, &name)?;
            let key = id(&name)?;
            research::pipeline::decide(owner, session, &key, &host, allow, None)?;
            session.save(owner.grant.expires_at)?;
            Ok(json!({"id": name, "host": host, "allowed": allow,
                "waiting_websites": session.state.agenda.pending_domains(&key)}))
        }
        Command::Scheduled => {
            let rows = session.state.agenda.entries.iter()
                .filter(|row| row.binding == binding)
                .map(|row| json!({
                    "id": row.plan.id, "source": row.plan.source, "revision": row.revision, "status": row.status,
                    "action": row.plan.action, "expires_at": row.plan.expires_at, "time_zone": row.plan.timezone,
                    "next_due": row.regular_due(), "reserved": row.reservation, "runs": row.runs.len(),
                    "last": row.runs.last(), "recurrence": row.plan.recurrence,
                    "quiet_hours": row.plan.quiet_hours, "run_requested": row.run_requested(),
                    "anchor": row.requests.iter().find_map(|request| request.regular)
                        .map_or(row.anchor, |regular| regular.anchor),
                    "waiting_websites": session.state.agenda.pending_domains(&row.plan.id),
                })).collect::<Vec<_>>();
            Ok(json!({"schedules": rows}))
        }
        Command::History { id: name } => {
            let entry = owned(session, &binding, &name)?;
            serde_json::to_value(entry).map_err(|_| unavailable())
        }
        Command::Pause(exact) => control(owner, session, &binding, exact, Control::Pause),
        Command::Resume(exact) => control(owner, session, &binding, exact, Control::Resume),
        Command::Cancel(exact) => control(owner, session, &binding, exact, Control::Cancel),
        Command::RunNow { exact, request } => {
            run_now(owner, session, &binding, &exact, request.as_deref())
        }
        Command::Snooze { exact, until } => control(
            owner,
            session,
            &binding,
            exact,
            Control::Snooze(instant(&until)?),
        ),
        Command::Withdraw { id, work } => {
            let entry = owned(session, &binding, &id)?;
            let run = entry
                .runs
                .iter_mut()
                .find(|row| row.work_id.as_str() == work)
                .ok_or(HostError::NotFound)?;
            if !matches!(
                run.inbox,
                Notification::Pending | Notification::Published | Notification::Withdrawn
            ) {
                return Err(HostError::NotFound);
            }
            withdraw_reminder(owner.dir, owner.record, owner.target.member(), &run.work_id)?;
            if run.inbox != Notification::Withdrawn {
                run.inbox = Notification::Withdrawn;
                if let Observation::Wake(result) = &mut run.observation {
                    result.forget();
                }
                if let Observation::Research(result) = &mut run.observation {
                    result.forget();
                }
                entry.release_source();
                session.save(owner.grant.expires_at)?;
            }
            Ok(json!({"withdrawn": work}))
        }
        Command::SaveResult { id, schedule, work } => {
            let row = owned(session, &binding, &schedule)?;
            let run = row
                .runs
                .iter()
                .find(|row| row.work_id.as_str() == work)
                .ok_or(HostError::NotFound)?;
            let Observation::Measured(evidence) = &run.observation else {
                return Err(denied("Für diesen Lauf liegt kein geprüfter Abruf vor."));
            };
            let delta = run.delta.ok_or_else(unavailable)?;
            let content = NoteContent {
                title: Some(format!("Quellenprüfung {schedule}")),
                text: format!(
                    "{}\n{}\nTreffergruppen: {}\nVergleich: {delta:?}\nBeleg: {}",
                    evidence.url,
                    evidence.observed_at,
                    evidence.distinct_matches,
                    evidence.matches_digest
                ),
                tags: vec!["research".into()],
                checklist: Vec::new(),
            };
            let author = Author::Assistant {
                source_work: run.work_id.clone(),
            };
            mutate(
                owner,
                session,
                &id,
                0,
                NoteChange::Create { author, content },
                None,
            )
        }
        Command::Diagnose(_)
        | Command::RunDue { .. }
        | Command::Enable { .. }
        | Command::Disable { .. } => Err(HostError::Revoked),
    }
}

fn enrollment(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    enable: bool,
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let previous = session
        .state
        .enrolled
        .iter()
        .find(|row| row.device == owner.target.member().device)
        .cloned();
    if enable && owner.enrollment(session).is_ok() {
        return Ok(json!({"state": "enabled", "expires_at": owner.grant.expires_at}));
    }
    if !enable && previous.is_none() {
        return Ok(json!({"state": "disabled"}));
    }
    if previous.is_none() && session.state.enrolled.len() >= MAX_DEVICES {
        return Err(denied(
            "Die Gerätegrenze für dieses Notizbuch ist erreicht.",
        ));
    }
    let next = owner.binding(session.next_revision()?)?;
    let token = digest(&(
        "harw.personal-uia.notebook.manage/v1",
        enable,
        &next,
        &previous,
    ))?;
    if !confirmed(confirmation, token)? {
        return Ok(json!({
            "state": "preview", "enable": enable, "confirmation": token, "expires_at": owner.grant.expires_at,
            "shared_with": "explicitly_enrolled_owner_devices_of_this_instance",
            "remote_setup_read": "approved_handoff_time_and_own_active_health_observation_only",
            "access": ["read_and_edit_all_notes", "review_own_reminders", "review_exact_public_sources","review_handed_off_local_setup_health"],
            "existing_schedules_on_this_device_will_stop": previous.is_some(),
            "existing_watches_on_this_device_will_end": previous.is_some(),
            "model_access": false, "automatic_research": false,
        }));
    }
    if let Some(previous) = &previous {
        session.state.diagnosis.withdraw(previous);
        session
            .state
            .watches
            .retain(|watch| &watch.binding != previous);
        session
            .state
            .scheduling
            .retain(|grant| &grant.binding != previous);
        session
            .state
            .planning
            .retain(|grant| &grant.binding != previous);
        session
            .state
            .sharing
            .retain(|share| &share.binding != previous);
        for row in &mut session.state.agenda.entries {
            if &row.binding == previous {
                scheduler::invalidate(owner, row, Status::Revoked)?;
            }
        }
        session
            .state
            .enrolled
            .retain(|row| row.device != previous.device);
    }
    if enable {
        session.state.enrolled.push(next);
    }
    session.save(owner.grant.expires_at)?;
    Ok(
        json!({"state": if enable { "enabled" } else { "disabled" }, "expires_at": owner.grant.expires_at}),
    )
}

fn sharing(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    requested: Option<Access>,
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let previous = session
        .state
        .sharing
        .iter()
        .find(|row| &row.binding == binding);
    let current = previous.map_or(Access::Off, |row| {
        if row.writable {
            Access::Edit
        } else {
            Access::Read
        }
    });
    if requested.is_none_or(|next| next == current) {
        if confirmation.is_some() && requested.is_none() {
            return Err(denied(INVALID_CONFIRMATION));
        }
        return Ok(json!({
            "state":"unchanged", "access":current, "sharing_revision":previous.map(|row| row.revision),
            "expires_at":owner.grant.expires_at,
        }));
    }
    let next = requested.ok_or(HostError::Revoked)?;
    let revision = std::num::NonZeroU64::new(session.next_revision()?).ok_or(HostError::Revoked)?;
    let token = digest(&(
        "harw.personal-uia.notebook.share/v1",
        binding,
        owner.record,
        owner.epoch,
        previous,
        revision,
        next,
    ))?;
    if !confirmed(confirmation, token)? {
        return Ok(json!({
            "state":"preview", "current":current, "access":next, "confirmation":token,
            "device":binding.device, "expires_at":owner.grant.expires_at,
            "visible":if next == Access::Off { Vec::<&str>::new() } else {
                vec!["current_note_text_including_archived","working_notes","this_enrollment_schedule_summaries","research_topics_with_evidence_references","links_of_notes_as_kind_and_state"]
            },
            "can_edit_unscheduled_plain_owner_notes":next == Access::Edit,
            "can_edit_structured_owner_notes":next == Access::Edit,
            "can_check_pin_and_archive_owner_notes":next == Access::Edit,
            "can_delete_owner_notes":next == Access::Edit,
            "can_edit_research_topics":next == Access::Edit,
            "can_link_owner_notes_and_topics":next == Access::Edit,
            "can_turn_owner_notes_into_facts_or_tasks_with_the_separate_memory_or_planning_release":next == Access::Edit,
            "can_stop_or_keep_schedules_of_this_enrollment_when_their_note_changes":next == Access::Edit,
            "revokes_schedule_controls_and_their_pending_reminders":session.state.scheduling.iter().any(|grant|&grant.binding==binding),
            "ends_watches_created_through_this_device":session.state.watches.iter().any(|watch|watch.granted && &watch.binding==binding),
            "can_start_jobs":false, "can_read_diagnoses":false, "can_grant_access":false,
            "model_access":false, "separate_setup_projection_unchanged":true,
        }));
    }
    super::scheduling::withdraw(owner, session, binding)?;
    session.state.sharing.retain(|row| &row.binding != binding);
    if next != Access::Off {
        session.state.sharing.push(super::store::Sharing {
            binding: binding.clone(),
            revision,
            writable: next == Access::Edit,
        });
    }
    owner.require_live(owner.grant.expires_at)?;
    session.save_guarded(owner.grant.expires_at, None, || {
        owner.require_live(owner.grant.expires_at).is_ok()
    })?;
    Ok(json!({
        "state":"applied","access":next,"sharing_revision":(next != Access::Off).then_some(revision),
        "expires_at":owner.grant.expires_at,
    }))
}

/// One reviewed note change together with its schedules. Nothing is saved.
pub(super) struct AppliedNote {
    pub(super) note: NoteReceipt,
    /// Covers the note revision, the choice and the affected schedules.
    pub(super) receipt: ContentDigest,
    pub(super) choice: Option<LinkChoice>,
    pub(super) schedules: Vec<WorkId>,
}

pub(super) enum StagedNote {
    Applied(AppliedNote),
    /// Linked schedules need a decision. They are unchanged in the agenda.
    ChoiceRequired,
    /// The same change was already recorded with another choice.
    Conflict,
}

pub(super) enum StageError {
    Note(KnowledgeError),
    Host(HostError),
}

/// Apply one note change and the owner's choice for its linked schedules to
/// the opened state. The caller saves once, or drops the session after every
/// other outcome than `Applied`, because the note is already changed in memory.
///
/// `fence` runs only for a chosen cancellation, once per affected schedule and
/// before any of them changes. A repeated command has no effect on schedules.
pub(super) fn stage_note(
    state: &mut State,
    key: &WorkId,
    expected: u64,
    change: NoteChange,
    choice: Option<LinkChoice>,
    now: Timestamp,
    fence: &mut dyn FnMut(&Entry) -> Result<(), HostError>,
) -> Result<StagedNote, StageError> {
    let reviewed = state.notes.get(key).and_then(|note| {
        let content = note.current.content.as_ref()?;
        Some((note.source()?, Zeroizing::new(content.text.clone())))
    });
    let note = state
        .notes
        .apply(key, expected, change, now)
        .map_err(StageError::Note)?;
    let stored = if note.replay {
        let stored = state.agenda.link_receipt(key, note.note.revision);
        if stored.map(|row| row.choice) != choice {
            return Ok(StagedNote::Conflict);
        }
        stored.cloned()
    } else if let Some(choice) = choice {
        if choice == LinkChoice::Cancel {
            for row in state.agenda.linked(key) {
                fence(row).map_err(StageError::Host)?;
            }
        }
        let reviewed = reviewed
            .as_ref()
            .map(|(source, text)| (source, text.as_str()));
        let receipt = state
            .agenda
            .resolve_links(reviewed, &note.note, choice, now)
            .map_err(|reason| StageError::Host(denied(reason)))?;
        Some(receipt)
    } else if state.agenda.linked(key).next().is_some() {
        return Ok(StagedNote::ChoiceRequired);
    } else {
        None
    };
    let (receipt, schedules) = match stored {
        Some(row) => (row.receipt, row.schedules),
        None => (
            digest(&("harw.assistant.note-change/v1", &note.note)).map_err(StageError::Host)?,
            Vec::new(),
        ),
    };
    Ok(StagedNote::Applied(AppliedNote {
        note,
        receipt,
        choice,
        schedules,
    }))
}

fn kind(action: &Action) -> &'static str {
    match action {
        Action::Reminder => "reminder",
        Action::PersonaAnniversary { .. } => "persona_anniversary",
        Action::SetupHealth { .. } => "setup_health",
        Action::Research { .. } => "research",
        Action::Briefing { .. } => "briefing",
        Action::Reflect { .. } => "reflect",
        Action::Survey { .. } => "survey",
    }
}

/// A briefing covers the time since the last one, so a single one has no use.
fn briefing_calendar(repeat: &Repeat, time_zone: &str) -> Result<Calendar, HostError> {
    let recurrence = repeat
        .recurrence(time_zone, 0)?
        .ok_or_else(|| denied("Ein Überblick benötigt eine Kalenderregel mit --every und --at."))?;
    Ok(Calendar {
        recurrence: Some(recurrence),
        quiet_hours: None,
    })
}

/// The text of the note goes to the model at every wake.
fn without_credentials(session: &Session<'_>, input: &Schedule) -> Result<(), HostError> {
    let secret = session
        .state
        .notes
        .get(&id(&input.note)?)
        .and_then(|note| note.current.content.as_ref())
        .is_some_and(|content| redact(&content.text) != content.text);
    if secret {
        return Err(denied(
            "Die Notiz enthält Zugangsdaten und darf nicht an ein Modell gehen.",
        ));
    }
    Ok(())
}

/// The plan validation checks the topic itself.
fn question(
    state: &State,
    binding: &Binding,
    topic: Option<&str>,
    goal_watch: Option<&str>,
) -> Result<Question, HostError> {
    if let Some(topic) = topic {
        return Ok(Question::Topic { id: id(topic)? });
    }
    let Some(name) = goal_watch else {
        return Ok(Question::Note {});
    };
    let key = id(name)?;
    let now = Timestamp::now();
    state
        .watches
        .iter()
        .find(|watch| {
            watch.id == key
                && &watch.binding == binding
                && matches!(watch.source, AssistantWatchSource::Goal { .. })
                && watch.status_at(now) == AssistantWatchStatus::Active
        })
        .map(|watch| Question::Goal {
            watch: watch.id.clone(),
            created: watch.created,
        })
        .ok_or_else(|| denied("Eine aktive eigene Beobachtung eines Ziels angeben."))
}

fn memory_pick(name: &str) -> Result<MemoryPick, HostError> {
    name.split_once('/')
        .filter(|(space, fact)| valid_fact_name(space) && valid_fact_name(fact))
        .map(|(space, fact)| MemoryPick {
            space: space.to_owned(),
            fact: fact.to_owned(),
        })
        .ok_or_else(|| denied("Erinnerung als SPACE/FACT angeben."))
}

/// The named memories of a topic research. A repeated name stays, so that the
/// review refuses it.
fn selectors(names: &[String]) -> Result<Vec<RecordSelector>, HostError> {
    names
        .iter()
        .map(|name| {
            memory_pick(name).map(|MemoryPick { space, fact }| RecordSelector { space, fact })
        })
        .collect()
}

/// Exactly what one topic research may send and where, for the owner's review.
/// A memory is named with its revision and its end, never with its text.
fn survey_budget(records: &[WorkRecordRef], record: &PersonalUiaRecord) -> Value {
    let mut sent = vec![
        "question_note",
        "selected_research_topic",
        "earlier_findings",
        "short_passages_of_read_pages",
    ];
    if !records.is_empty() {
        sent.push("released_memories");
    }
    let mut budget = json!({
        "role": "survey", "tools": false, "model_calls_per_run": 2,
        "searches_per_run": 4, "pages_per_run": 8,
        "rolling_24h_checks_per_instance": MAX_WEB_PER_DAY,
        "new_websites": "ask_the_owner_first",
        "sent_to_model": sent,
        "missed": "coalesce_one", "retries": 0,
    });
    if !records.is_empty() {
        let route = record.model_route.as_ref();
        let rows: Vec<Value> = records
            .iter()
            .map(|row| {
                let named = json!({
                    "space": row.space, "fact": row.fact, "revision": row.revision,
                });
                with_term(named, Some(row.expires_at))
            })
            .collect();
        budget["memories"] = json!({
            "records": rows,
            "readers": record.canonical_session,
            "processor": {
                "provider": route.map(|route| &route.provider),
                "model": route.map(|route| &route.model),
            },
            "read_by": "findings_step_only",
            "never_sent_to": ["planned_searches", "search_service", "websites"],
            "if_withdrawn": "the_run_ends_as_source_withdrawn",
        });
    }
    budget
}

/// Exactly what one wake may send and where, for the owner's review.
fn wake_budget(plan: &Plan, record: &PersonalUiaRecord) -> Value {
    let route = record.model_route.as_ref();
    let mut sent = Vec::new();
    let mut memories: &[MemoryPick] = &[];
    match &plan.action {
        Action::Reflect {
            about,
            memories: picks,
            ..
        } => {
            sent.extend(["question_note", "previous_progress_of_this_schedule"]);
            match about {
                Question::Note {} => {}
                Question::Topic { .. } => sent.push("selected_research_topic"),
                Question::Goal { .. } => sent.push("state_of_the_selected_goal_watch"),
            }
            if !picks.is_empty() {
                sent.push("selected_memories");
            }
            memories = picks;
        }
        _ => sent.extend([
            "focus_note",
            "outcomes_of_research_and_setup_checks",
            "excerpts_of_delivered_reminders",
            "states_of_own_watches",
            "number_of_waiting_approvals",
            "active_research_topics",
            "messages_of_reflections",
        ]),
    }
    json!({
        "role": kind(&plan.action),
        "provider": route.map(|route| &route.provider),
        "model": route.map(|route| &route.model),
        "model_calls_per_wake": 1, "tools": false, "network": false,
        "max_wakes_per_day": MAX_WAKES_PER_DAY,
        "sent_to_model": sent,
        "never_sent": ["search_terms", "urls", "page_text"],
        "not_checked": ["work_list", "approvals_without_a_watch"],
        "memories": memories,
        "each_memory_needs_its_own_outreach_release": true,
        "missed": "coalesce_one", "retries": 0,
    })
}

fn mutate(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    raw_id: &str,
    expected: u64,
    change: NoteChange,
    choice: Option<LinkChoice>,
) -> Result<Value, HostError> {
    let key = id(raw_id)?;
    let staged = stage_note(
        &mut session.state,
        &key,
        expected,
        change,
        choice,
        Timestamp::now(),
        &mut |row| jobs::cancel(owner, row),
    );
    let applied = applied(&session.state, &key, staged)?;
    if !applied.note.replay {
        session.save(owner.grant.expires_at)?;
    }
    Ok(report(&applied))
}

/// The applied change, or why nothing was changed.
fn applied(
    state: &State,
    key: &WorkId,
    staged: Result<StagedNote, StageError>,
) -> Result<AppliedNote, HostError> {
    let staged = staged.map_err(|error| match error {
        StageError::Note(error) => denied(&error.to_string()),
        StageError::Host(error) => error,
    })?;
    match staged {
        StagedNote::Applied(applied) => Ok(applied),
        StagedNote::Conflict => Err(denied(
            "Diese Änderung wurde bereits mit einer anderen Entscheidung für die verknüpften Termine gespeichert.",
        )),
        StagedNote::ChoiceRequired => {
            let rows = state
                .agenda
                .linked(key)
                .map(|row| {
                    let due = row
                        .regular_due()
                        .map_or_else(|| "ohne nächsten Termin".to_owned(), |at| at.to_string());
                    format!(
                        "{} ({}, {due})",
                        row.plan.id.as_str(),
                        kind(&row.plan.action)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(denied(&format!(
                "Nichts wurde geändert. Verknüpfte Termine: {rows}. Mit --linked cancel beenden oder mit --linked detach samt geprüftem Text bis zu ihrem Ende behalten, auch wenn die Notiz gelöscht wird."
            )))
        }
    }
}

fn report(applied: &AppliedNote) -> Value {
    let ids = |wanted| {
        if applied.choice == Some(wanted) {
            applied.schedules.as_slice()
        } else {
            &[]
        }
    };
    json!({
        "receipt": applied.note, "linked": applied.choice, "link_receipt": applied.receipt,
        "invalidated_schedules": ids(LinkChoice::Cancel),
        "detached_schedules": ids(LinkChoice::Detach),
    })
}

fn link_target(sight: &Sight<'_>, state: &State, to: LinkTo) -> Result<LinkTarget, HostError> {
    let work = |name: &str| WorkId::try_from_str(name).map_err(|_| denied("Ungültige ID."));
    if let Some(name) = &to.note {
        return Ok(LinkTarget::Note { id: id(name)? });
    }
    if let Some(name) = &to.memory {
        let MemoryPick { space, fact } = memory_pick(name)?;
        return Ok(LinkTarget::Memory { space, fact });
    }
    if let Some(name) = &to.job {
        return Ok(LinkTarget::Job { id: work(name)? });
    }
    if let Some(name) = &to.evidence {
        let (schedule, run) = name
            .split_once('/')
            .ok_or_else(|| denied("Beleg als SCHEDULE/RUN angeben."))?;
        return Ok(LinkTarget::Evidence {
            schedule: id(schedule)?,
            run: work(run)?,
        });
    }
    if to.goal == to.task.is_some() {
        return Err(denied("Genau ein Ziel der Verknüpfung angeben."));
    }
    links::planned(sight, state, to.task.as_deref())
}

fn link_topic(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    exact: &Exact,
    edit: LinkEdit,
) -> Result<Value, HostError> {
    let key = id(&exact.id)?;
    let receipt = session
        .state
        .notes
        .link_topic(&key, exact.revision, edit, Timestamp::now())
        .map_err(|refusal| denied(&refusal.to_string()))?;
    if !receipt.replay {
        session.save(owner.grant.expires_at)?;
    }
    Ok(json!({"receipt": receipt}))
}

/// Notes and topics that point to this note.
fn linked_from(state: &State, note: &WorkId) -> Vec<Value> {
    state
        .notes
        .pointing_to(note)
        .into_iter()
        .map(|(source, link)| json!({"from": source, "state": link}))
        .collect()
}

/// Where a note becomes a fact or a task: the local owner or one released
/// device. Each checks its own rights at every call.
pub(super) trait Desk {
    fn scope(&self) -> ContentDigest;

    /// Preview or write one new fact.
    fn remember(
        &self,
        pick: &MemoryPick,
        text: &str,
        mutation: &str,
        confirm: Option<&str>,
    ) -> Result<Value, HostError>;

    /// Preview or add one draft task.
    fn task(
        &self,
        grant: &planning::Grant,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
    ) -> Result<Converted, HostError>;
}

impl Desk for Owner<'_> {
    fn scope(&self) -> ContentDigest {
        self.scope
    }

    fn remember(
        &self,
        pick: &MemoryPick,
        text: &str,
        mutation: &str,
        confirm: Option<&str>,
    ) -> Result<Value, HostError> {
        self.target.promote_note(
            self.home,
            self.dir,
            self.record,
            (self.grant.revision, self.grant.expires_at),
            (pick.space.as_str(), pick.fact.as_str()),
            text,
            mutation,
            confirm,
        )
    }

    fn task(
        &self,
        grant: &planning::Grant,
        note: &NoteRef,
        objective: &str,
        confirm: bool,
    ) -> Result<Converted, HostError> {
        let added = grant.add_task(self, note, objective, confirm)?;
        Ok(Converted {
            target: added.target,
            revision: added.revision,
            pin: Some(added.pin),
            existing: added.existing,
            review: added.review.to_string(),
        })
    }
}

/// What a note becomes. It never becomes a goal.
pub(super) enum Becomes {
    Fact(MemoryPick),
    /// The own wording of the task, if the owner gave one.
    Task(Option<String>),
}

/// One exact note revision whose text may leave the notebook.
pub(super) struct Origin {
    pub(super) note: NoteRef,
    title: Option<String>,
    text: Zeroizing<String>,
    /// Without this only an already finished conversion is answered.
    pub(super) latest: bool,
}

impl Origin {
    fn new(state: &State, exact: &Exact) -> Result<Self, HostError> {
        Self::at(state, &exact.id, exact.revision)
    }

    pub(super) fn at(state: &State, name: &str, revision: u64) -> Result<Self, HostError> {
        let changed = || denied("Aktive Notizrevision prüfen.");
        let note = state.notes.get(&id(name)?).ok_or(HostError::NotFound)?;
        let rows = || note.history.iter().chain([&note.current]);
        let row = rows()
            .find(|row| row.revision == revision)
            .filter(|row| !row.archived)
            .ok_or_else(changed)?;
        let content = row.content.as_ref().ok_or_else(changed)?;
        if rows().any(|row| matches!(row.author, Author::Setup { .. })) {
            return Err(denied(
                "Ein Einrichtungsbeleg kann nicht umgewandelt werden.",
            ));
        }
        if redact(&content.text) != content.text {
            return Err(denied(
                "Die Notiz enthält Zugangsdaten und kann nicht umgewandelt werden.",
            ));
        }
        Ok(Self {
            note: NoteRef {
                id: note.id.clone(),
                revision: row.revision,
                receipt: row.receipt,
            },
            title: content.title.clone(),
            text: Zeroizing::new(content.text.clone()),
            latest: note.current.revision == row.revision,
        })
    }

    fn objective<'a>(&'a self, own: Option<&'a str>) -> &'a str {
        own.or(self.title.as_deref())
            .unwrap_or_else(|| self.text.trim())
    }
}

/// The new entry as previewed, created or found.
pub(super) struct Converted {
    pub(super) target: LinkTarget,
    pub(super) revision: u64,
    pub(super) pin: Option<ContentDigest>,
    /// An earlier call already created it, and this one changed nothing.
    pub(super) existing: bool,
    /// Names the exact effect for the confirmation.
    pub(super) review: String,
}

impl Becomes {
    /// Preview the effect without `confirm`, otherwise run it once. Both take
    /// the ordinary path of their store with all its rights.
    pub(super) fn run(
        &self,
        desk: &dyn Desk,
        state: &State,
        binding: &Binding,
        origin: &Origin,
        confirm: Option<&str>,
    ) -> Result<Converted, HostError> {
        match self {
            Self::Fact(pick) => {
                let MemoryPick { space, fact } = pick;
                let name = digest(&(
                    "harw.personal-uia.note-fact/v1",
                    desk.scope(),
                    &origin.note,
                    space,
                    fact,
                ))?
                .to_string();
                let mutation = format!("note-{}", name.get(..32).ok_or_else(unavailable)?);
                let reply = desk.remember(pick, &origin.text, &mutation, confirm)?;
                Ok(Converted {
                    target: LinkTarget::Memory {
                        space: space.clone(),
                        fact: fact.clone(),
                    },
                    revision: reply["record_revision"].as_u64().ok_or_else(unavailable)?,
                    pin: None,
                    existing: reply["state"] == "replayed",
                    review: reply["confirmation"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                })
            }
            Self::Task(own) => {
                let grant = state
                    .planning
                    .iter()
                    .find(|grant| &grant.binding == binding)
                    .ok_or_else(|| {
                        denied("Zuerst einen Plan mit planning --plan --access edit freigeben.")
                    })?;
                let objective = origin.objective(own.as_deref());
                desk.task(grant, &origin.note, objective, confirm.is_some())
            }
        }
    }

    fn preview(&self, state: &State, binding: &Binding, origin: &Origin) -> Value {
        match self {
            Self::Fact(pick) => json!({
                "space": pick.space, "fact": pick.fact, "text": origin.text.as_str(),
            }),
            Self::Task(own) => json!({
                "text": origin.objective(own.as_deref()),
                "project": state.planning.iter().find(|grant| &grant.binding == binding)
                    .map(|grant| grant.selection.workspace()),
                "status": "draft", "starts_work": false,
            }),
        }
    }

    pub(super) fn unfinished(&self) -> HostError {
        HostError::Storage(
            match self {
                Self::Fact(_) => {
                    "Der Fakt ist gespeichert, seine Verknüpfung mit der Notiz noch nicht. Derselbe Befehl ergänzt nur die Verknüpfung."
                }
                Self::Task(_) => {
                    "Die Aufgabe ist angelegt, ihre Verknüpfung mit der Notiz noch nicht. Derselbe Befehl ergänzt nur die Verknüpfung."
                }
            }
            .into(),
        )
    }
}

/// A conversion runs its effect only after the link is certain to fit. It can
/// therefore not take part in the fence of a running schedule.
fn unfenced(row: &Entry) -> Result<(), HostError> {
    if row.reservation.is_some()
        || row
            .runs
            .iter()
            .any(|run| run.inbox == Notification::Pending)
    {
        return Err(denied(
            "Ein Termin dieser Notiz läuft gerade oder hat eine offene Meldung. Zuerst abwarten, beenden oder --linked detach wählen.",
        ));
    }
    Ok(())
}

/// Turn one exact note revision into a fact or a draft task and link the note
/// to it. The preview changes nothing. A repeated command finds the entry it
/// created and at most adds the missing link.
fn convert(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    exact: &Exact,
    becomes: &Becomes,
    choice: Option<LinkChoice>,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    let origin = Origin::new(&session.state, exact)?;
    let planned = becomes.run(owner, &session.state, binding, &origin, None)?;
    if !origin.latest && !planned.existing {
        return Err(denied("Aktive Notizrevision prüfen."));
    }
    // Every refusal of the link comes before the effect.
    let key = origin.note.id.clone();
    let change = NoteChange::Link {
        target: planned.target.clone(),
        basis: false,
        revision: planned.revision,
        pin: planned.pin,
    };
    let staged = stage_note(
        &mut session.state,
        &key,
        exact.revision,
        change,
        choice,
        Timestamp::now(),
        &mut unfenced,
    );
    let applied = applied(&session.state, &key, staged)?;
    if planned.existing {
        if !applied.note.replay {
            let sight = Sight::owner(owner, binding);
            links::current(&sight, &session.state, &planned.target)?;
            session.save(owner.grant.expires_at)?;
        }
        return Ok(json!({"state": "replayed", "target": planned.target,
            "revision": planned.revision, "note": report(&applied)}));
    }
    let token = digest(&(
        "harw.personal-uia.note-conversion/v1",
        binding,
        &planned.review,
        &origin.note,
        choice,
    ))?;
    if !confirmed(confirm, token)? {
        return Ok(json!({
            "state": "preview", "confirmation": token, "source": origin.note,
            "creates": becomes.preview(&session.state, binding, &origin),
            "affected_schedules": applied.schedules, "note_is_kept": true, "model_access": false,
        }));
    }
    owner.require_live(owner.grant.expires_at)?;
    let review = Some(planned.review.as_str());
    let created = becomes.run(owner, &session.state, binding, &origin, review)?;
    if created.target != planned.target
        || created.revision != planned.revision
        || created.pin != planned.pin
    {
        return Err(becomes.unfinished());
    }
    session
        .save(owner.grant.expires_at)
        .map_err(|_| becomes.unfinished())?;
    Ok(json!({"state": "applied", "target": created.target,
        "revision": created.revision, "note": report(&applied)}))
}

pub(super) fn confirmed(supplied: Option<&str>, token: ContentDigest) -> Result<bool, HostError> {
    match supplied {
        Some(value) if value != token.to_string() => Err(denied(INVALID_CONFIRMATION)),
        Some(_) => Ok(true),
        None => Ok(false),
    }
}

/// Fence expired work first, then let the state drop settled rows. One
/// damaged job keeps its own row but cannot block new appointments.
fn make_room(owner: &Owner<'_>, session: &mut Session<'_>, incoming: usize, now: Timestamp) {
    if session.state.crowded(incoming) {
        for row in &mut session.state.agenda.entries {
            if now >= row.plan.expires_at
                && (row.status.active() || row.reservation.is_some() || row.wake().is_some())
            {
                // An unfenced row stays unchanged and keeps its slot.
                let _ = scheduler::invalidate(owner, row, Status::Expired);
            }
        }
    }
    session.state.make_room(incoming, now);
}

/// Resolve the exact active note revision. Shared by single schedules and
/// series so that both review the same source and instants.
fn reviewed_plan(
    session: &Session<'_>,
    input: &Schedule,
    action: Action,
) -> Result<Plan, HostError> {
    let source = session
        .state
        .notes
        .get(&id(&input.note)?)
        .and_then(|note| note.source())
        .filter(|source| source.revision == input.revision)
        .ok_or_else(|| denied("Aktive Notizrevision prüfen."))?;
    Ok(Plan {
        id: id(&input.id)?,
        source,
        action,
        due_at: instant(&input.due_at)?,
        timezone: input.time_zone.clone(),
        expires_at: instant(&input.expires_at)?,
        recurrence: None,
        quiet_hours: None,
    })
}

/// What a setup check may do, as shown before its approval.
fn setup_budget(scope: Option<&SetupScope>) -> Value {
    let Some(scope) = scope else {
        return json!({"role":"local_setup_status","network":false,"resolves_credentials":false,
            "remote_setup_read":"five_status_flags_and_observation_time_for_this_enrollment_only",
            "changes_configuration":false,"starts_services":false,"automatic_repair":false,
            "checks":["local_configuration","private_auth_metadata","local_storage","provider_and_uia_configuration"],
            "missed":"coalesce_one","change_rule":"local_status_or_configuration_revision_changed"});
    };
    let mut budget = json!({
        "role":"local_setup_status_extended", "network":scope.online_update_check,
        "resolves_credentials":false,
        "remote_setup_read":"five_status_flags_check_states_expiry_bucket_and_version_for_this_enrollment_only",
        "changes_configuration":false, "starts_services":false, "automatic_repair":false,
        "checks":["local_configuration","private_auth_metadata","local_storage","provider_and_uia_configuration",
            "gateway_service","local_listener","update","access_expiry","onion_identity","configuration","setup_steps"],
        "missed":"coalesce_one",
        "change_rule":"new_finding_nearer_expiry_new_version_or_new_drift",
        // Read-only commands for the operator. No run starts one of them.
        "next_steps":{
            "gateway_service":"harw gateway status",
            "local_listener":"harw gateway status",
            "update":"harw update --check",
            "access_expiry":"harw device list",
            "onion_identity":"harw setup progress",
            "configuration":"harw setup status",
            "setup_steps":"harw setup progress",
        },
    });
    if scope.online_update_check {
        budget["update_request"] = json!({"requests_per_run":1,"redirects":0,"retries":0,
            "timeout_seconds":10,"credentials":false});
    }
    budget
}

fn schedule(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: Binding,
    input: Schedule,
    action: Action,
    calendar: Calendar,
) -> Result<Value, HostError> {
    let mut plan = reviewed_plan(session, &input, action)?;
    // The first occurrence follows only from the reviewed start, never from
    // the clock, so preview, confirmation and replay approve the same plan.
    if let Some(rule) = &calendar.recurrence {
        plan.due_at = rule.first(plan.due_at).map_err(denied)?;
    }
    plan.recurrence = calendar.recurrence;
    plan.quiet_hours = calendar.quiet_hours;
    let now = Timestamp::now();
    let approval = owner.approval(&binding, &plan)?;
    let is_confirmed = confirmed(input.confirm.as_deref(), approval)?;
    if let Some(existing) = session.state.agenda.find(&plan.id) {
        if existing.plan != plan || existing.binding != binding || existing.approval != approval {
            return Err(denied("Diese Termin-ID ist bereits vergeben."));
        }
        return Ok(
            json!({"state": existing.status, "replay": true, "revision": existing.revision,
            "id": existing.plan.id, "next_due": existing.regular_due()}),
        );
    }
    if let Action::PersonaAnniversary { calendar_year, .. } = &plan.action
        && session.state.agenda.has_anniversary(*calendar_year)
    {
        return Err(denied(
            "Für diesen Jahrestag besteht bereits ein Termin oder ein Ergebnis.",
        ));
    }
    plan.validate(&session.state.notes, now, owner.grant.expires_at)
        .map_err(denied)?;
    if !is_confirmed {
        let local = plan
            .due_at
            .in_tz(&plan.timezone)
            .map_err(|_| denied("Ungültige Zeitzone."))?;
        let budget = if matches!(plan.action, Action::PersonaAnniversary { .. }) {
            Some(json!({
                "role":"persona_anniversary", "network":false, "repeats":false,
                "requires_unchanged_persona":true, "respects_pause_and_quiet_hours":true,
                "mute_space":"persona", "mute_fact":"birthday",
                "approved_message":session.state.notes.resolve(&plan.source).map(|note| &note.text),
            }))
        } else if let Action::SetupHealth { scope, .. } = &plan.action {
            Some(setup_budget(scope.as_ref()))
        } else if plan.thinks() {
            Some(wake_budget(&plan, owner.record))
        } else if let Action::Survey { records, .. } = &plan.action {
            Some(survey_budget(records, owner.record))
        } else {
            plan.research().then(|| {
                json!({
                    "role": "researcher-web", "exact_public_https_get": 1, "redirects": 0,
                    "max_bytes": MAX_WEB_BYTES, "timeout_seconds": WEB_TIMEOUT_SECS,
                    "rolling_24h_checks_per_instance": MAX_WEB_PER_DAY, "term_stays_local": true,
                    "change_rule": "distinct_normalized_sentences_containing_the_term",
                    "missed": "coalesce_one", "retries": 0,
                })
            })
        };
        let mut preview = json!({"state": "preview", "plan": plan, "due_local": local.to_string(),
            "budget": budget, "model_calls": if plan.surveys() { 2 } else { u8::from(plan.thinks()) }, "confirmation": approval,
            "notification_destination": "this_device_reminder_inbox"});
        if plan.thinks() || plan.surveys() {
            preview["notification_destination"] = json!("assistant_inbox");
            preview["approved_message"] = json!(
                session
                    .state
                    .notes
                    .resolve(&plan.source)
                    .map(|note| &note.text)
            );
        }
        if matches!(
            plan.action,
            Action::Research {
                source_turn: Some(_),
                ..
            }
        ) {
            preview["notification_destination"] = Value::Null;
            preview["result_destination"] = json!("notebook_history");
            preview["budget"]["includes_conversation"] = json!(false);
            preview["budget"]["repeats"] = json!(false);
        }
        if let Some(rule) = &plan.recurrence {
            preview["recurrence"] = recurrence::preview(&plan, rule)?;
            if matches!(plan.action, Action::Reminder) {
                preview["approved_message"] = json!(
                    session
                        .state
                        .notes
                        .resolve(&plan.source)
                        .map(|note| &note.text)
                );
            }
        }
        if plan.quiet_hours.is_some() {
            preview["notices_in_quiet_hours"] = json!("held_until_the_end");
        }
        return Ok(preview);
    }
    make_room(owner, session, 1, now);
    session
        .state
        .agenda
        .register(
            plan.clone(),
            &session.state.notes,
            binding,
            approval,
            now,
            owner.grant.expires_at,
        )
        .map_err(denied)?;
    session.save(plan.expires_at.min(owner.grant.expires_at))?;
    Ok(
        json!({"state": "scheduled", "id": plan.id, "revision": 1, "next_due": plan.first_due(), "replay": false}),
    )
}

/// Expand a reviewed first occurrence into ordinary one-shot reminders at
/// the same local time. Each date is counted from the original anchor, so a
/// shifted DST day never moves later ones. A skipped local time resolves to
/// the later valid instant, an ambiguous one to its first occurrence. An
/// occurrence expires when the next is due, so an outage never causes a burst.
fn occurrences(first: Plan, every_days: u16, count: u8) -> Result<Vec<Plan>, HostError> {
    if !(1..=90).contains(&every_days) || !(2..=30).contains(&count) {
        return Err(denied(
            "Eine Erinnerungsserie umfasst 2 bis 30 Termine im Abstand von 1 bis 90 Tagen.",
        ));
    }
    let anchor = first
        .due_at
        .in_tz(&first.timezone)
        .map_err(|_| denied("Ungültige Zeitzone."))?;
    let due = (0..i64::from(count))
        .map(|index| {
            Span::new()
                .try_days(index * i64::from(every_days))
                .and_then(|days| anchor.checked_add(days))
                .map(|local| local.timestamp())
                .map_err(|_| denied("Die Termine der Serie sind nicht darstellbar."))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if due.last().is_none_or(|last| *last >= first.expires_at) {
        return Err(denied(
            "Das geprüfte Ende muss nach dem letzten Termin der Serie liegen.",
        ));
    }
    let ends = due.iter().skip(1).copied().chain([first.expires_at]);
    due.iter()
        .zip(ends)
        .enumerate()
        .map(|(index, (due_at, expires_at))| {
            Ok(Plan {
                id: id(&format!("{}-{:02}", first.id.as_str(), index + 1))?,
                due_at: *due_at,
                expires_at,
                ..first.clone()
            })
        })
        .collect()
}

fn remind_series(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: Binding,
    input: Schedule,
    every_days: u16,
    count: u8,
) -> Result<Value, HostError> {
    let first = reviewed_plan(session, &input, Action::Reminder)?;
    let source = first.source.clone();
    let plans = occurrences(first, every_days, count)?;
    let now = Timestamp::now();
    // The scheduler recomputes exactly this approval for every single row.
    let approvals = plans
        .iter()
        .map(|plan| owner.approval(&binding, plan))
        .collect::<Result<Vec<_>, _>>()?;
    let ids = plans.iter().map(|plan| &plan.id).collect::<Vec<_>>();
    let existing = plans
        .iter()
        .filter_map(|plan| session.state.agenda.find(&plan.id))
        .collect::<Vec<_>>();
    if !existing.is_empty() {
        let same = existing.len() == plans.len()
            && existing
                .iter()
                .zip(plans.iter().zip(&approvals))
                .all(|(row, (plan, approval))| {
                    row.plan == *plan && row.binding == binding && row.approval == *approval
                });
        if !same {
            return Err(denied("Eine Termin-ID dieser Serie ist bereits vergeben."));
        }
        let open = existing.iter().filter(|row| row.status.active()).count();
        return Ok(json!({"state": "scheduled", "replay": true, "ids": ids, "open": open}));
    }
    for plan in &plans {
        plan.validate(&session.state.notes, now, owner.grant.expires_at)
            .map_err(denied)?;
    }
    let open = session
        .state
        .agenda
        .entries
        .iter()
        .filter(|row| row.status.active() && now < row.plan.expires_at)
        .count();
    if open.saturating_add(plans.len()) > MAX_ACTIVE {
        return Err(denied(&format!(
            "Die Serie überschreitet die Grenze von {MAX_ACTIVE} offenen Terminen dieses Notizbuchs."
        )));
    }
    // The notebook revision keeps a cancelled and later removed series from
    // being revived by its old command.
    let token = digest(&(
        "harw.personal-uia.notebook.reminder-series/v1",
        &binding,
        session.next_revision()?,
        &approvals,
    ))?;
    if !confirmed(input.confirm.as_deref(), token)? {
        let rows = plans
            .iter()
            .map(|plan| {
                let local = plan
                    .due_at
                    .in_tz(&plan.timezone)
                    .map_err(|_| denied("Ungültige Zeitzone."))?;
                Ok(json!({"id": plan.id, "due_at": plan.due_at,
                    "due_local": local.to_string(), "expires_at": plan.expires_at}))
            })
            .collect::<Result<Vec<_>, HostError>>()?;
        return Ok(json!({
            "state": "preview", "confirmation": token, "occurrences": rows,
            "approved_message": session.state.notes.resolve(&source).map(|note| &note.text),
            "repeats": true, "every_days": every_days, "count": count,
            "time_zone": input.time_zone, "missed": "expire_when_the_next_is_due",
            "model_calls": 0, "notification_destination": "this_device_reminder_inbox",
        }));
    }
    make_room(owner, session, plans.len(), now);
    for (plan, approval) in plans.iter().zip(&approvals) {
        let added = session
            .state
            .agenda
            .register(
                plan.clone(),
                &session.state.notes,
                binding.clone(),
                *approval,
                now,
                owner.grant.expires_at,
            )
            .map_err(denied)?;
        if !added {
            return Err(denied("Eine Termin-ID dieser Serie ist bereits vergeben."));
        }
    }
    // The first occurrence ends first. One save publishes all rows or none.
    let deadline = plans
        .iter()
        .map(|plan| plan.expires_at)
        .fold(owner.grant.expires_at, Ord::min);
    session.save(deadline)?;
    Ok(json!({"state": "scheduled", "replay": false, "ids": ids, "open": ids.len()}))
}

/// Exactly the ID form created by [`occurrences`].
fn in_series(base: &WorkId, member: &WorkId) -> bool {
    member
        .as_str()
        .strip_prefix(base.as_str())
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|number| number.len() == 2 && number.bytes().all(|b| b.is_ascii_digit()))
}

fn cancel_series(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    base: &str,
    confirmation: Option<&str>,
) -> Result<Value, HostError> {
    let base = id(base)?;
    let open = |row: &Entry| {
        &row.binding == binding
            && matches!(row.plan.action, Action::Reminder)
            && row.status.active()
            && in_series(&base, &row.plan.id)
    };
    let selected = session
        .state
        .agenda
        .entries
        .iter()
        .filter(|row| open(row))
        .map(|row| (row.plan.id.clone(), row.revision))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Err(HostError::NotFound);
    }
    let token = digest(&(
        "harw.personal-uia.notebook.reminder-series-cancel/v1",
        binding,
        &base,
        &selected,
    ))?;
    if !confirmed(confirmation, token)? {
        let rows = session
            .state
            .agenda
            .entries
            .iter()
            .filter(|row| open(row))
            .map(|row| {
                json!({"id": row.plan.id, "revision": row.revision,
                    "source": row.plan.source, "next_due": row.regular_due()})
            })
            .collect::<Vec<_>>();
        return Ok(json!({"state": "preview", "confirmation": token, "schedules": rows}));
    }
    // One series registers all its rows at the same instant. A separately
    // confirmed reminder with a matching ID keeps the ordinary cancelled
    // state, because its own command is not bound to the notebook revision.
    let approved = session
        .state
        .agenda
        .entries
        .iter()
        .filter(|row| &row.binding == binding && in_series(&base, &row.plan.id))
        .map(|row| row.approved_at)
        .collect::<Vec<_>>();
    // The common approval is withdrawn. Fencing is idempotent, so a repeated
    // command can continue after an error without a partial calendar write.
    for row in &mut session.state.agenda.entries {
        if open(row) {
            let together = approved.iter().filter(|at| **at == row.approved_at).count();
            let status = if together > 1 {
                Status::Revoked
            } else {
                Status::Cancelled
            };
            scheduler::invalidate(owner, row, status)?;
        }
    }
    session.save(owner.grant.expires_at)?;
    let ids = selected.iter().map(|(key, _)| key).collect::<Vec<_>>();
    Ok(json!({"state": "cancelled", "ids": ids}))
}

fn owned<'a>(
    session: &'a mut Session<'_>,
    binding: &Binding,
    name: &str,
) -> Result<&'a mut Entry, HostError> {
    session
        .state
        .agenda
        .find_mut(&id(name)?)
        .filter(|row| &row.binding == binding)
        .ok_or(HostError::NotFound)
}

fn control(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    exact: Exact,
    operation: Control,
) -> Result<Value, HostError> {
    let row = owned(session, binding, &exact.id)?;
    if matches!(operation, Control::Cancel) && row.revision == exact.revision && row.status.active()
    {
        jobs::cancel(owner, row)?;
        row.suppress_pending();
    }
    let key = row.plan.id.clone();
    adjust(
        &mut session.state.agenda,
        &key,
        exact.revision,
        operation,
        Timestamp::now(),
    )
    .map_err(denied)?;
    let row = owned(session, binding, &exact.id)?;
    let result = json!({"id": row.plan.id, "revision": row.revision, "status": row.status, "next_due": row.regular_due()});
    session.save(owner.grant.expires_at)?;
    Ok(result)
}

/// Change one schedule. A pause withdraws a requested run, so the unfinished
/// progress of its topic research goes with it. Otherwise that progress would
/// use up the regular date. The owner's answers about websites stay.
pub(super) fn adjust(
    agenda: &mut Agenda,
    id: &WorkId,
    expected: u64,
    operation: Control,
    now: Timestamp,
) -> Result<(), &'static str> {
    let row = agenda.find_mut(id).ok_or("Termin nicht gefunden.")?;
    let withdrawn = matches!(operation, Control::Pause) && row.run_requested();
    row.control(expected, operation, now)?;
    if withdrawn {
        agenda.drop_survey(id);
    }
    Ok(())
}

/// Store the request for one additional run under the standing approval. The
/// due pass executes it like every other run, so no budget, pause or fence is
/// passed by here.
fn run_now(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    exact: &Exact,
    request: Option<&str>,
) -> Result<Value, HostError> {
    let key = id(&exact.id)?;
    let request = match request {
        Some(name) => id(name)?,
        None => id(&format!("run-{}", exact.revision))?,
    };
    let row = owned(session, binding, &exact.id)?;
    if row.approval != owner.approval(binding, &row.plan)? {
        return Err(HostError::Revoked);
    }
    links::refresh(owner, session)?;
    let new = session
        .state
        .agenda
        .request_run(
            &key,
            binding,
            &session.state.notes,
            &request,
            exact.revision,
            Timestamp::now(),
        )
        .map_err(|refusal| match refusal {
            RunRefusal::Conflict => denied(
                "Der Termin wurde geändert, oder diese Kennung gehört zu einem anderen Lauf.",
            ),
            RunRefusal::Refused(reason) => denied(reason),
        })?;
    if new {
        session.save(owner.grant.expires_at)?;
    }
    let row = owned(session, binding, &exact.id)?;
    let known = row.requests.iter().find(|known| known.id == request);
    let state = match known {
        Some(known) if known.regular.is_some() => "requested",
        Some(known) if known.run.is_some() => "finished",
        _ => "withdrawn",
    };
    Ok(
        json!({"id": row.plan.id, "revision": row.revision, "request": request, "state": state,
        "next_due": row.regular_due(), "replay": !new}),
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod link_tests {
    use super::*;
    use clap::Parser;
    use harw_knowledge::workbench::assistant::{AssistantScope, Notebook};
    use harw_types::DeviceId;
    use jiff::SignedDuration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn state(now: Timestamp) -> TestResult<(State, WorkId)> {
        let scope = ContentDigest::of(b"instance");
        let mut notes = Notebook::new(AssistantScope::from_catalog_digest(scope));
        let key = WorkId::try_from_str("trip")?;
        let source = notes
            .apply(
                &key,
                0,
                NoteChange::Create {
                    author: Author::Owner,
                    content: read_content(b"Buy the ticket".as_slice(), false)?,
                },
                now,
            )?
            .note;
        let expires_at = now.checked_add(SignedDuration::from_secs(3600))?;
        let plan = Plan {
            id: WorkId::try_from_str("one")?,
            source,
            action: Action::Reminder,
            due_at: now.checked_add(SignedDuration::from_secs(60))?,
            timezone: "UTC".into(),
            expires_at,
            recurrence: None,
            quiet_hours: None,
        };
        let binding = Binding {
            device: DeviceId::try_from_str("owner")?,
            enrollment: 1,
            grant_revision: std::num::NonZeroU64::MIN,
            digest: ContentDigest::of(b"grant"),
        };
        let mut agenda = Agenda::default();
        agenda.register(
            plan,
            &notes,
            binding,
            ContentDigest::of(b"review"),
            now,
            expires_at,
        )?;
        let state = State {
            notes,
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda,
            enrolled: Vec::new(),
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: Vec::new(),
            diagnosis: Default::default(),
            watches: Vec::new(),
        };
        Ok((state, key))
    }

    /// The outcome and how many schedules were fenced.
    fn stage(
        state: &mut State,
        key: &WorkId,
        choice: Option<LinkChoice>,
        now: Timestamp,
    ) -> TestResult<(StagedNote, usize)> {
        let mut fenced = 0;
        let staged = stage_note(
            state,
            key,
            1,
            NoteChange::Pin { pinned: true },
            choice,
            now,
            &mut |_| {
                fenced += 1;
                Ok(())
            },
        )
        .map_err(|_| "stage")?;
        Ok((staged, fenced))
    }

    #[test]
    fn even_a_pin_needs_a_choice_for_a_linked_schedule() -> TestResult {
        let now = Timestamp::now();
        let (mut state, key) = state(now)?;
        let (staged, fenced) = stage(&mut state, &key, None, now)?;
        assert!(matches!(staged, StagedNote::ChoiceRequired));
        assert_eq!(fenced, 0);
        assert_eq!(state.agenda.linked(&key).count(), 1);
        assert_eq!(state.agenda.entries[0].status, Status::Scheduled);
        Ok(())
    }

    #[test]
    fn a_replay_repeats_only_the_recorded_choice_without_a_second_fence() -> TestResult {
        let now = Timestamp::now();
        for (choice, other, fences) in [
            (LinkChoice::Cancel, LinkChoice::Detach, 1),
            (LinkChoice::Detach, LinkChoice::Cancel, 0),
        ] {
            let (mut state, key) = state(now)?;
            let (staged, fenced) = stage(&mut state, &key, Some(choice), now)?;
            let StagedNote::Applied(first) = staged else {
                return Err("not applied".into());
            };
            assert!(!first.note.replay);
            assert_eq!((first.schedules.len(), fenced), (1, fences));
            let (staged, fenced) = stage(&mut state, &key, Some(choice), now)?;
            let StagedNote::Applied(second) = staged else {
                return Err("not replayed".into());
            };
            assert!(second.note.replay);
            assert_eq!((second.receipt, fenced), (first.receipt, 0));
            for wrong in [None, Some(other)] {
                let (staged, fenced) = stage(&mut state, &key, wrong, now)?;
                assert!(matches!(staged, StagedNote::Conflict));
                assert_eq!(fenced, 0);
            }
        }
        Ok(())
    }

    #[derive(Parser)]
    struct Parse {
        #[command(flatten)]
        args: NotebookArgs,
    }

    #[test]
    fn only_note_changes_accept_a_choice_for_linked_schedules() {
        let prefix = ["notebook", "--device", "owner", "--instance", "named"];
        let exact = ["--id", "trip", "--revision", "1", "--linked", "detach"];
        let accepted =
            |tail: &[&str]| Parse::try_parse_from([&prefix[..], tail, &exact[..]].concat()).is_ok();
        for tail in [
            &["edit"][..],
            &["pin"],
            &["archive"],
            &["delete"],
            &["check", "--item", "1"],
            &["link", "--note", "other"],
            &["unlink", "--item", "1"],
            &["remember", "--space", "home", "--fact", "trip"],
            &["task"],
        ] {
            assert!(accepted(tail), "{tail:?}");
        }
        for tail in [
            &["pause"][..],
            &["resume"],
            &["cancel"],
            &["run-now"],
            &["link", "--note", "other", "--topic"],
        ] {
            assert!(!accepted(tail), "{tail:?}");
        }
    }

    #[test]
    fn a_link_names_exactly_one_target() {
        let head = [
            "notebook",
            "--device",
            "owner",
            "--instance",
            "named",
            "link",
            "--id",
            "trip",
            "--revision",
            "1",
        ];
        let accepted = |tail: &[&str]| Parse::try_parse_from([&head[..], tail].concat()).is_ok();
        for tail in [
            &["--note", "other", "--source"][..],
            &["--memory", "home/trip"],
            &["--job", "job:1.2"],
            &["--goal", "--topic"],
            &["--task", "ticket"],
            &["--evidence", "watch/work:1"],
        ] {
            assert!(accepted(tail), "{tail:?}");
        }
        for tail in [
            &[][..],
            &["--goal", "--task", "ticket"],
            &["--note", "other", "--source", "--topic"],
        ] {
            assert!(!accepted(tail), "{tail:?}");
        }
    }

    #[test]
    fn a_conversion_needs_a_free_schedule_and_the_exact_revision() -> TestResult {
        let now = Timestamp::now();
        let (mut state, key) = state(now)?;
        let exact = |revision| Exact {
            id: "trip".into(),
            revision,
        };
        let origin = Origin::new(&state, &exact(1))?;
        assert!(origin.latest);
        assert_eq!(origin.objective(None), "Buy the ticket");
        assert_eq!(origin.objective(Some("Go")), "Go");
        assert!(Origin::new(&state, &exact(2)).is_err());
        let link = || NoteChange::Link {
            target: LinkTarget::Memory {
                space: "home".into(),
                fact: "trip".into(),
            },
            basis: false,
            revision: 1,
            pin: None,
        };
        let staged = stage_note(&mut state, &key, 1, link(), None, now, &mut unfenced);
        assert!(applied(&state, &key, staged).is_err());
        let (mut state, key) = self::state(now)?;
        state.agenda.entries[0].reservation = Some(harw_ops::workbench::agenda::Reservation {
            due_at: now,
            reserved_at: now,
            revision: 1,
        });
        let cancel = Some(LinkChoice::Cancel);
        let staged = stage_note(&mut state, &key, 1, link(), cancel, now, &mut unfenced);
        assert!(applied(&state, &key, staged).is_err());
        assert!(state.agenda.entries[0].reservation.is_some());
        let detach = Some(LinkChoice::Detach);
        let (mut state, key) = self::state(now)?;
        let staged = stage_note(&mut state, &key, 1, link(), detach, now, &mut unfenced);
        assert!(!applied(&state, &key, staged)?.note.replay);
        // The earlier revision still answers a repeated command.
        assert!(!Origin::new(&state, &exact(1))?.latest);
        let staged = stage_note(&mut state, &key, 1, link(), detach, now, &mut unfenced);
        assert!(applied(&state, &key, staged)?.note.replay);
        Ok(())
    }
}

#[cfg(test)]
mod wake_tests {
    use clap::Parser;
    use harw_knowledge::workbench::assistant::{AssistantScope, Notebook};
    use harw_ops::workbench::agenda::Agenda;

    use super::*;
    use crate::personal_uia_workbench::watches::sample;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Parser)]
    struct Parse {
        #[command(flatten)]
        args: NotebookArgs,
    }

    fn parse(command: &str, tail: &[&str]) -> Result<Command, clap::Error> {
        let head = [
            "notebook",
            "--device",
            "owner",
            "--instance",
            "named",
            command,
            "--id",
            "think",
            "--note",
            "question",
            "--revision",
            "1",
            "--due-at",
            "2026-10-23T00:00:00Z",
            "--expires-at",
            "2026-12-23T00:00:00Z",
        ];
        Parse::try_parse_from([&head[..], tail].concat()).map(|parsed| parsed.args.command)
    }

    #[test]
    fn a_briefing_needs_a_calendar_rule() -> TestResult {
        let Command::Briefing { schedule, repeat } = parse("briefing", &[])? else {
            return Err("another command".into());
        };
        assert!(briefing_calendar(&repeat, &schedule.time_zone).is_err());
        let daily = ["--every", "daily", "--at", "08:00", "--count", "5"];
        let Command::Briefing { schedule, repeat } = parse("briefing", &daily)? else {
            return Err("another command".into());
        };
        let calendar = briefing_calendar(&repeat, &schedule.time_zone)?;
        assert_eq!(calendar.recurrence.map(|rule| rule.jitter_seconds), Some(0));
        assert!(calendar.quiet_hours.is_none());
        assert!(parse("briefing", &["--memory", "home/garden"]).is_err());
        Ok(())
    }

    #[test]
    fn a_reflection_has_one_question_and_named_memories() -> TestResult {
        let both = ["--topic", "offers", "--goal-watch", "launch"];
        assert!(parse("reflect", &both).is_err());
        let tail = ["--memory", "home/garden", "--memory", "home/trip"];
        let Command::Reflect {
            repeat, memories, ..
        } = parse("reflect", &tail)?
        else {
            return Err("another command".into());
        };
        assert!(repeat.recurrence("UTC", 0)?.is_none());
        let picks = memories
            .iter()
            .map(|name| memory_pick(name))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(picks[1].space, "home");
        assert_eq!(picks[1].fact, "trip");
        for invalid in ["garden", "/garden", "home/", "home/../garden"] {
            assert!(memory_pick(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn only_an_active_own_goal_watch_is_a_question() -> TestResult {
        let mut goal = sample("goal")?;
        goal.source = AssistantWatchSource::Goal {
            node: None,
            goal: "launch".into(),
        };
        goal.created = 7;
        let binding = goal.binding.clone();
        let scope = AssistantScope::from_catalog_digest(ContentDigest::of(b"instance"));
        let mut state = State {
            notes: Notebook::new(scope),
            setup_proposal: None,
            setup_steps: Vec::new(),
            agenda: Agenda::default(),
            enrolled: vec![binding.clone()],
            sharing: Vec::new(),
            planning: Vec::new(),
            scheduling: Vec::new(),
            diagnosis: Default::default(),
            watches: vec![goal, sample("work")?],
        };
        assert_eq!(
            question(&state, &binding, None, Some("goal"))?,
            Question::Goal {
                watch: WorkId::try_from_str("goal")?,
                created: 7,
            }
        );
        assert_eq!(question(&state, &binding, None, None)?, Question::Note {});
        assert!(question(&state, &binding, None, Some("work")).is_err());
        let mut other = binding.clone();
        other.enrollment = 9;
        assert!(question(&state, &other, None, Some("goal")).is_err());
        state.watches[0].status = AssistantWatchStatus::Finished;
        assert!(question(&state, &binding, None, Some("goal")).is_err());
        Ok(())
    }

    #[test]
    fn a_research_keeps_every_named_memory_for_its_review() -> TestResult {
        let tail = [
            "--topic",
            "offers",
            "--memory",
            "home/garden",
            "--memory",
            "home/garden",
        ];
        let Command::Survey { memories, .. } = parse("survey", &tail[..2])? else {
            return Err("another command".into());
        };
        assert!(memories.is_empty());
        let Command::Survey { memories, .. } = parse("survey", &tail)? else {
            return Err("another command".into());
        };
        // The review refuses the repeated name, it is not dropped here.
        let picks = selectors(&memories)?;
        assert_eq!(picks.len(), 2);
        assert!(
            picks
                .iter()
                .all(|pick| pick.space == "home" && pick.fact == "garden")
        );
        assert!(selectors(&["home/../garden".to_owned()]).is_err());
        Ok(())
    }

    #[test]
    fn the_review_of_a_research_names_its_memories_without_their_text() -> TestResult {
        let record = reviewed_record()?;
        let plain = survey_budget(&[], &record);
        assert!(plain.get("memories").is_none());
        assert_eq!(
            plain["sent_to_model"],
            json!([
                "question_note",
                "selected_research_topic",
                "earlier_findings",
                "short_passages_of_read_pages"
            ])
        );
        let memory = WorkRecordRef {
            space: "home".into(),
            fact: "garden".into(),
            revision: std::num::NonZeroU64::new(3).ok_or("revision")?,
            digest: ContentDigest::of(b"text"),
            grant_revision: std::num::NonZeroU64::MIN,
            expires_at: Timestamp::UNIX_EPOCH,
        };
        let budget = survey_budget(&[memory], &record);
        let shown = &budget["memories"];
        assert_eq!(shown["records"][0]["space"], "home");
        assert_eq!(shown["records"][0]["fact"], "garden");
        assert_eq!(shown["records"][0]["revision"], 3);
        assert_eq!(
            shown["records"][0]["expires_at"],
            json!(Timestamp::UNIX_EPOCH)
        );
        assert_eq!(shown["readers"], "canonical");
        assert_eq!(shown["processor"]["provider"], "local");
        assert_eq!(shown["processor"]["model"], "small");
        assert_eq!(shown["read_by"], "findings_step_only");
        assert_eq!(budget["sent_to_model"][4], "released_memories");
        Ok(())
    }

    fn reviewed_record() -> TestResult<PersonalUiaRecord> {
        Ok(serde_json::from_value(json!({
            "instance": {"scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1_u8; 32],
                "tenant": "tenant", "user_id": "user"}, "instance_id": "assistant"},
            "coordinator_node": "issuer",
            "coordinator_key": vec![1_u8; 32],
            "canonical_session": "canonical",
            "definition": {"id": "definition", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 1,
            "model_route": {"provider": "local", "model": "small"},
        }))?)
    }

    #[test]
    fn the_review_names_the_model_and_everything_it_gets() -> TestResult {
        let record = reviewed_record()?;
        let now = Timestamp::now();
        let plan = Plan {
            id: WorkId::try_from_str("think")?,
            source: harw_knowledge::workbench::assistant::NoteRef {
                id: WorkId::try_from_str("question")?,
                revision: 1,
                receipt: ContentDigest::of(b"note"),
            },
            action: Action::Reflect {
                about: Question::Note {},
                memories: vec![memory_pick("home/garden")?],
                processor: ContentDigest::of(b"route"),
            },
            due_at: now,
            timezone: "UTC".into(),
            expires_at: now,
            recurrence: None,
            quiet_hours: None,
        };
        let budget = wake_budget(&plan, &record);
        assert_eq!(budget["role"], "reflect");
        assert_eq!(budget["model_calls_per_wake"], 1);
        assert_eq!(budget["tools"], false);
        assert_eq!(budget["memories"][0]["fact"], "garden");
        assert!(
            budget["sent_to_model"]
                .as_array()
                .is_some_and(|sent| sent.contains(&json!("selected_memories")))
        );
        assert_eq!(budget["provider"], "local");
        assert_eq!(budget["model"], "small");
        Ok(())
    }
}
