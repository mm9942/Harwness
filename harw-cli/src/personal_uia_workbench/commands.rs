//! Explicit local Owner actions. Free text is read from bounded stdin before
//! entering the authority transaction. No note text is parsed as a schedule.

use std::{
    io::{IsTerminal as _, Read},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use harw_knowledge::workbench::{
    MAX_NOTE_BYTES,
    assistant::{Author, NoteChange, NoteContent, valid_id, valid_text},
};
use harw_memory::facts::redact;
use harw_ops::workbench::agenda::{
    Action, Binding, Control, Entry, MAX_ACTIVE, MAX_WEB_BYTES, MAX_WEB_PER_DAY, Notification,
    Observation, Plan, Status, WEB_TIMEOUT_SECS,
};
use harw_protocol::uia::{AssistantOwnerWorkReference, MAX_ASSISTANT_SUBMIT_TEXT_BYTES};
use harw_session_host::{
    HostError, PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt,
};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, WorkId};
use jiff::{Span, Timestamp};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{
    personal_uia_grant::Target, personal_uia_outreach::withdraw_reminder,
    personal_uia_provision::INVALID_CONFIRMATION,
};

use super::{
    Owner, Session, denied, digest, jobs, research, scheduler, store::MAX_DEVICES, unavailable,
    with_owner,
};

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
    /// Absoluter Zeitpunkt mit UTC-Offset (RFC 3339).
    #[arg(long)]
    due_at: String,
    /// IANA-Zeitzone für die Anzeige. Prüfungen wiederholen sich in festem Sekundenabstand,
    /// eine Erinnerungsserie behält die lokale Uhrzeit.
    #[arg(long, default_value = "UTC")]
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
    },
    /// Heftet die Notiz an oder löst sie mit --undo.
    Pin {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        undo: bool,
    },
    /// Archiviert die Notiz oder öffnet sie mit --undo. Alte Termine bleiben gesperrt.
    Archive {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        undo: bool,
    },
    /// Löscht alle Textrevisionen und sperrt verknüpfte Termine. Frühere Inbox-Kopien separat zurückziehen.
    Delete(Exact),
    /// Prüft oder bestätigt eine einmalige Erinnerung mit dem Text der angegebenen Notiz.
    Remind(Schedule),
    /// Prüft oder bestätigt eine begrenzte Erinnerungsserie zur gleichen Ortszeit.
    ///
    /// --due-at ist der erste Termin, --expires-at das ausschließliche Ende des letzten.
    /// Ein verpasster Termin verfällt, sobald der nächste fällig ist.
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
    /// Prüft den lokalen Einrichtungsstand eines bereits übergebenen Belegs ohne Netzwerk oder Reparaturen.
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
    },
    /// Prüft eine öffentliche HTTPS-Quelle einmal aus einem bestätigten Gespräch oder wiederholt.
    Research {
        #[command(flatten)]
        schedule: Schedule,
        /// Gesprächsbeleg aus send --export für genau einen Abruf. Bei Vorschau und Bestätigung die
        /// unveränderte eigene Nachricht über stdin übergeben. Sie bleibt lokal.
        #[arg(long, conflicts_with_all = ["every_seconds", "max_runs", "notify_changes"])]
        source: Option<PathBuf>,
        /// Öffentliche HTTPS-URL ohne Zugangsdaten, Query, Fragment oder Weiterleitung.
        #[arg(long)]
        url: String,
        /// Lokaler Suchbegriff, der nie an die Quelle übertragen wird.
        #[arg(long)]
        term: String,
        #[arg(long, required_unless_present = "source")]
        every_seconds: Option<u32>,
        #[arg(long, required_unless_present = "source")]
        max_runs: Option<u16>,
        /// Nur bei geänderten, neu gefundenen oder weggefallenen Treffern benachrichtigen.
        #[arg(long)]
        notify_changes: bool,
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
            json!({"version":1,"instance":args.instance,"device":args.device,"result":report}),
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
    let report = local_command(home, target, args.command, stdin)?;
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
    let (input, turn) = match &command {
        Command::Create(edit) | Command::Edit { edit, .. } => {
            (Some(read_content(text, edit.structured)?), None)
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
            (None, Some(source))
        }
        _ => (None, None),
    };
    with_owner(home, target, None, |owner, session| {
        dispatch(owner, session, command, input, turn)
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
        ),
        Command::Edit { edit, revision } => mutate(
            owner,
            session,
            &edit.id,
            revision,
            NoteChange::Replace {
                content: input.ok_or_else(unavailable)?,
            },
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
            let key = id(&name)?;
            let note = session.state.notes.get(&key).ok_or(HostError::NotFound)?;
            let linked = session.state.agenda.entries.iter().filter(|row| row.plan.source.id == key)
                .map(|row| json!({"id": row.plan.id, "status": row.status,
                    "source_revision": row.plan.source.revision, "this_device": row.binding == binding}))
                .collect::<Vec<_>>();
            Ok(json!({
                "id": note.id, "created_at": note.created_at, "current": note.current,
                "history": history.then_some(&note.history), "schedules": linked,
            }))
        }
        Command::Check { exact, item, undo } => {
            let index = item
                .checked_sub(1)
                .ok_or_else(|| denied("Listennummern beginnen bei 1."))?;
            mutate(
                owner,
                session,
                &exact.id,
                exact.revision,
                NoteChange::Check { index, done: !undo },
            )
        }
        Command::Pin { exact, undo } => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Pin { pinned: !undo },
        ),
        Command::Archive { exact, undo } => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Archive { archived: !undo },
        ),
        Command::Delete(exact) => mutate(
            owner,
            session,
            &exact.id,
            exact.revision,
            NoteChange::Delete,
        ),
        Command::Remind(input) => schedule(owner, session, binding, input, Action::Reminder),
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
                || schedule(owner, session, binding, input, action),
            )
        }
        Command::SetupHealth {
            schedule: input,
            source_receipt,
            every_seconds,
            max_runs,
            notify_changes,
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
            crate::setup_cmd::scheduled_health(owner.home, owner.target.profile_name(), receipt)
                .map_err(|_| denied("Lokaler Einrichtungsbeleg nicht verfügbar."))?;
            schedule(
                owner,
                session,
                binding,
                input,
                Action::SetupHealth {
                    receipt,
                    interval_seconds: every_seconds,
                    max_runs,
                    notify_changes,
                },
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
        } => {
            let (source_turn, interval_seconds, max_runs) =
                match (source, turn, every_seconds, max_runs) {
                    (Some(_), Some(reference), None, None) if !notify_changes => {
                        (Some(verified_turn(owner, &reference)?), 0, 1)
                    }
                    (None, None, Some(interval), Some(runs)) => (None, interval, runs),
                    _ => return Err(denied("Gesprächsaufträge erlauben genau einen Abruf.")),
                };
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
            )
        }
        Command::Scheduled => {
            let rows = session.state.agenda.entries.iter()
                .filter(|row| row.binding == binding)
                .map(|row| json!({
                    "id": row.plan.id, "source": row.plan.source, "revision": row.revision, "status": row.status,
                    "action": row.plan.action, "expires_at": row.plan.expires_at, "time_zone": row.plan.timezone,
                    "next_due": row.next_due, "reserved": row.reservation, "runs": row.runs.len(),
                    "last": row.runs.last(),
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
            "model_access": false, "automatic_research": false,
        }));
    }
    if let Some(previous) = &previous {
        session.state.diagnosis.withdraw(previous);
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
                vec!["current_note_text_including_archived","working_notes","this_enrollment_schedule_summaries"]
            },
            "can_edit_unscheduled_plain_owner_notes":next == Access::Edit,
            "revokes_schedule_controls_and_their_pending_reminders":session.state.scheduling.iter().any(|grant|&grant.binding==binding),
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

fn mutate(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    raw_id: &str,
    expected: u64,
    change: NoteChange,
) -> Result<Value, HostError> {
    let key = id(raw_id)?;
    let receipt = session
        .state
        .notes
        .apply(&key, expected, change, Timestamp::now())
        .map_err(|error| denied(&error.to_string()))?;
    let mut stopped = Vec::new();
    if !receipt.replay {
        for row in &mut session.state.agenda.entries {
            if row.plan.source.id == key && (row.status.active() || row.wake().is_some()) {
                scheduler::invalidate(owner, row, Status::SourceChanged)?;
                stopped.push(row.plan.id.clone());
            }
        }
        session.save(owner.grant.expires_at)?;
    }
    Ok(json!({"receipt": receipt, "invalidated_schedules": stopped}))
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
    })
}

fn schedule(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: Binding,
    input: Schedule,
    action: Action,
) -> Result<Value, HostError> {
    let plan = reviewed_plan(session, &input, action)?;
    let now = Timestamp::now();
    let approval = owner.approval(&binding, &plan)?;
    let is_confirmed = confirmed(input.confirm.as_deref(), approval)?;
    if let Some(existing) = session.state.agenda.find(&plan.id) {
        if existing.plan != plan || existing.binding != binding || existing.approval != approval {
            return Err(denied("Diese Termin-ID ist bereits vergeben."));
        }
        return Ok(
            json!({"state": existing.status, "replay": true, "revision": existing.revision,
            "id": existing.plan.id, "next_due": existing.next_due}),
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
        } else if matches!(plan.action, Action::SetupHealth { .. }) {
            Some(
                json!({"role":"local_setup_status","network":false,"resolves_credentials":false,
                "remote_setup_read":"five_status_flags_and_observation_time_for_this_enrollment_only",
                "changes_configuration":false,"starts_services":false,"automatic_repair":false,
                "checks":["local_configuration","private_auth_metadata","local_storage","provider_and_uia_configuration"],
                "missed":"coalesce_one","change_rule":"local_status_or_configuration_revision_changed"}),
            )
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
            "budget": budget, "model_calls": 0, "confirmation": approval,
            "notification_destination": "this_device_reminder_inbox"});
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
        json!({"state": "scheduled", "id": plan.id, "revision": 1, "next_due": plan.due_at, "replay": false}),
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
                    "source": row.plan.source, "next_due": row.next_due})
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
    row.control(exact.revision, operation, Timestamp::now())
        .map_err(denied)?;
    let result = json!({"id": row.plan.id, "revision": row.revision, "status": row.status, "next_due": row.next_due});
    session.save(owner.grant.expires_at)?;
    Ok(result)
}

#[cfg(test)]
mod tests;
