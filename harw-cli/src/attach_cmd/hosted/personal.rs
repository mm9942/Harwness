//! The CLI and standalone full-screen client share one authenticated route.
//! No ordinary coding session, private room or local model is opened here.

mod activity;
mod artifact;
mod assigned;
mod history;
mod inbox;
mod info;
pub(crate) mod local;
mod notebook;
mod owner;
mod setup;
mod slots;
mod store;
mod submit;

use std::{
    io::{IsTerminal as _, Read as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_tui::hosted::personal::slots::{Domain, attachments, notices, threads};
use harw_tui::hosted::personal::{
    AssistantConnector, Command, DocumentReader, OptionRow, TurnChoice, View,
};
use harwness_sdk::{
    AssistantAvailability, AssistantCapability as Capability, AssistantCycleConfirmation,
    AssistantHistoryMessage, AssistantInstanceKey, AssistantPermissionsReply,
    AssistantPresentationClient, AssistantPresentationSnapshot as Snapshot, AssistantSubmitReceipt,
    PersonalUiaSelection, PersonalUiaUpdate, ThreadId,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use super::{PinnedSource, discovery, in_process::personal as own};
use crate::{cli::GlobalArgs, output::Printer, personal_uia_local_access as local_access};
use info::LifecycleScope;
pub(crate) use slots::transcript_vault;
use store::Store;
pub(crate) use store::{VerifiedDefinition, VerifiedSelection, verified_selections};

/// Separates the protected state of this client from every other surface.
const DOMAIN: &str = "harw.cli.personal-chat.v1";
const NOT_SELECTED: &str = "Persönliche UIA zuerst mit --instance oder in der Auswahl festlegen.";
const CHANGED: &str = "Die geprüfte Ansicht hat sich geändert. Auswahl oder Verlauf erneut öffnen.";
const UNAVAILABLE: &str = "Keine aktuelle Freigabe oder Verbindung zu dieser persönlichen UIA.";
const UNCERTAIN: &str =
    "Versand unbestätigt. Beleg prüfen und Verlauf laden. Keine automatische Wiederholung.";

#[derive(Debug, Args)]
pub struct ChatArgs {
    /// Eingerichteter Onion-Alias des freigegebenen Koordinators.
    #[arg(long, value_name = "ALIAS")]
    host: Option<String>,
    /// Öffnet das eigene Gespräch direkt auf diesem Server. Vorher einmalig mit
    /// „uia local-access enable“ erlauben. Ist es erlaubt, geht es auch ohne diese Angabe.
    #[arg(long, conflicts_with = "host")]
    local: bool,
    /// Exakte ID aus „uia discover“. Ohne ID gilt die geschützte Auswahl.
    #[arg(long, value_name = "ID")]
    instance: Option<String>,
    /// Ohne Unterbefehl startet die interaktive Ansicht.
    #[command(subcommand)]
    operation: Option<Operation>,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Speichert die aktuelle Auswahl dieses Geräts für diesen Host.
    Select,
    /// Zeigt den bestätigten Namen, Status und die wirksamen Geräterechte.
    Status,
    /// Liest nur die der gewählten UIA zugeordneten DoD-Hinweise mit eigener Operatorfreigabe.
    Assigned,
    /// Listet gesondert freigegebene Endpunkte oder liest einen bestätigten Status.
    Endpoints {
        #[arg(long)]
        review: Option<String>,
    },
    /// Prüft genau einen lokal freigegebenen Lernvorschlag.
    Learning(owner::Learning),
    /// Prüft und ändert freigegebene Erinnerungen dieser Instanz.
    Memory(owner::Memory),
    /// Liest oder bearbeitet einen gesondert freigegebenen Ziel- oder Planstand.
    Planning(owner::Planning),
    /// Prüft den Terminplan oder bestätigt eine Änderung nach Vorschau.
    Scheduling(owner::Scheduling),
    /// Legt Erinnerungen und Seitenprüfungen an, bearbeitet sie oder setzt sie fort.
    Automation(owner::Automation),
    /// Prüft die Kontaktregeln der aktuellen Assistenz.
    Outreach(owner::Outreach),
    /// Zeigt den gemeinsamen Lesestand mit der neuesten Seite.
    Inbox,
    /// Markiert den geprüften Verlauf auf den eigenen Geräten als gelesen.
    MarkRead {
        #[arg(long)]
        review: String,
    },
    /// Zeigt Erinnerungen und Ergebnisse mit eigener Freigabe, neueste zuerst.
    Notices {
        #[arg(long)]
        unread: bool,
        #[arg(long, requires = "review")]
        after: Option<String>,
        #[arg(long)]
        review: Option<String>,
    },
    /// Markiert genau einen Hinweis auf allen eigenen Geräten als gelesen.
    NoticeAck {
        #[arg(long)]
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        review: String,
    },
    /// Zeigt oder ändert, wann der Assistent sich von selbst melden darf.
    Contact(slots::ContactArguments),
    /// Liest geprüfte Ergebnisse und entscheidet nach Vorschau darüber.
    Results(slots::ResultArguments),
    /// Liest Recherchethemen und ändert sie nach Vorschau.
    Topics(slots::TopicsArguments),
    /// Zeigt Beobachtungen, legt sie nach Vorschau an oder beendet sie.
    Watches(slots::WatchesArguments),
    /// Zeigt die Regeln für Hintergrundarbeit, pausiert sie oder schränkt sie nach Vorschau ein.
    Policy(slots::PolicyArguments),
    /// Zeigt, worauf eigene Aufträge des Assistenten warten, und beantwortet es.
    Approvals(slots::ApprovalsArguments),
    /// Startet, beendet, pausiert und steuert Aufträge nach Vorschau.
    Work(slots::WorkArguments),
    /// Zeigt Vorschläge aus dem Hauptgespräch und entscheidet nach Vorschau darüber.
    Proposals(slots::ProposalsArguments),
    /// Zeigt die Offline-Kopie des Gesprächs, schaltet sie ein oder löscht sie.
    OfflineCopy(slots::TranscriptArguments),
    /// Zeigt andere Chats, gibt ihnen nach Vorschau eine Anweisung oder stoppt sie.
    Sessions(slots::SessionsArguments),
    /// Merkt Nachrichten nach Vorschau, zeigt wartende Texte und nimmt Gemerktes zurück.
    Remember(slots::RememberArguments),
    /// Lädt eine Seite. --before lädt ältere sichtbare Einträge vor dieser ID.
    History {
        #[arg(long, value_name = "MESSAGE", conflicts_with = "item")]
        before: Option<String>,
        /// Öffnet genau diese sichtbare Nachricht im begrenzten Rückblick.
        #[arg(long, value_name = "MESSAGE")]
        item: Option<String>,
        /// Liest einen weiteren Textteil dieser Nachricht, beginnend bei 2.
        #[arg(long, requires = "item", value_parser=clap::value_parser!(u16).range(2..=1025))]
        part: Option<u16>,
        /// Zeigt danach jede neu gespeicherte Nachricht einmal. Endet mit Strg+C.
        #[arg(long, conflicts_with_all = ["before", "item"])]
        follow: bool,
    },
    /// Erstellt aus stdin ausschließlich einen lokalen Dokumententwurf zur Prüfung.
    Draft {
        #[arg(long, value_enum)]
        kind: artifact::Input,
    },
    /// Sendet einmalig den Text von stdin nach Prüfung der neuesten Seite.
    Send {
        /// Prüfsumme der aktuellen Seite aus „history“.
        #[arg(long)]
        review: String,
        /// Schreibt nach sicherer Bestätigung den Arbeitsbezug in eine neue private Datei.
        #[arg(long, value_name = "PATH")]
        export: Option<PathBuf>,
        /// Sendet diese Datei mit. Für mehrere Dateien wiederholen.
        #[arg(long, value_name = "PATH")]
        attach: Vec<PathBuf>,
    },
    /// Fragt einen unbestätigten Versand ausschließlich lesend ab.
    Receipt,
    /// Entfernt lokal den geprüften offenen Beleg. Kein erneuter Versand.
    Acknowledge {
        #[arg(long)]
        review: String,
    },
    /// Zeigt die eigenständig freigegebenen Modelloptionen.
    Settings,
    /// Zeigt die zuletzt für dieses Gerät freigegebene lokale Einrichtung.
    Setup,
    /// Freigegebene Notizen und Termine des ausgewählten Geräts.
    Notebook(notebook::Arguments),
    /// Genau eine vollständige Nachricht für eine neue private Notiz prüfen.
    SuggestNote {
        #[arg(long)]
        item: String,
        /// Prüfwert des sichtbaren Beitrags aus history.
        #[arg(long)]
        review: String,
        /// Erst die unveränderte Vorschau ausdrücklich bestätigen.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Übernimmt genau die ausgewählte Option der geprüften Einstellung.
    Apply {
        #[arg(long, value_name = "NUMBER")]
        index: usize,
        #[arg(long)]
        review: String,
    },
    /// Zeigt die eigenständig freigegebene Pause oder Fortsetzung.
    Lifecycle,
    /// Pausiert diese Instanz nach eigener Owner-Freigabe.
    Pause {
        #[arg(long)]
        review: String,
    },
    /// Setzt genau die zuletzt geprüfte pausierte Instanz fort.
    Resume {
        #[arg(long)]
        review: String,
    },
    /// Pausiert nur neue Arbeit. Gespräch und laufende Arbeit gehen weiter.
    PauseWork {
        #[arg(long)]
        review: String,
    },
    /// Lässt nach Prüfung wieder neue Arbeit zu.
    ResumeWork {
        #[arg(long)]
        review: String,
    },
    /// Fragt die aktuelle Persona-Revision mit eigener Freigabe ab.
    Persona,
    /// Öffnet eine private Statusreferenz und merkt sie nach erfolgreichem Abruf.
    Watch {
        #[arg(long, value_enum)]
        kind: Kind,
        #[arg(long, value_name = "PATH")]
        reference: PathBuf,
    },
    /// Aktualisiert den Status des zuletzt ausgewählten Hintergrundauftrags.
    Activity {
        /// Zeigt stattdessen bis zu eine Stunde lang jede Änderung der laufenden Arbeit.
        #[arg(long)]
        follow: bool,
    },
    /// Zeigt, woran die Assistenz arbeitet, was wartet und was beendet ist.
    Tasks(activity::TasksArgs),
    /// Entfernt lokale Auswahl, Leseposition, offenen Beleg und Statusbezug.
    Forget {
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Kind {
    Cycle,
    WorkDriver,
}

pub(crate) fn run(global: &GlobalArgs, args: ChatArgs) -> Result<(), String> {
    let printer = Printer::new(global.output());
    let operation = args
        .operation
        .or_else(|| global.json.then_some(Operation::Status));
    if let Some(Operation::Draft { kind }) = &operation {
        return artifact::local(*kind, &printer);
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_ref()
        .is_some_and(|expected| expected != &profile)
    {
        return Err(CHANGED.into());
    }
    let Some(host) = args.host else {
        let instance = args.instance.as_deref();
        return run_local(&printer, &home, &profile, args.local, instance, operation);
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| UNAVAILABLE)?;
    runtime.block_on(async {
        let mut chat = Chat::connect(&home, &profile, &host, args.instance).await?;
        let Some(operation) = operation else {
            return chat.interactive().await;
        };
        if matches!(operation, Operation::Activity { follow: true }) {
            return chat.follow_activity(&printer).await;
        }
        if matches!(operation, Operation::History { follow: true, .. }) {
            return chat.follow_history(&printer).await;
        }
        let asked = slots::asked_once(&operation);
        let mut report = match chat.cli(operation).await {
            Ok(report) => report,
            Err(error) => chat.offline_report(asked, error)?,
        };
        report.view.rows.append(&mut report.cli_notes);
        chat.verify().await?;
        if report.view.expired() {
            return Err(CHANGED.into());
        }
        printer.value(&report.view.text(), report.json)
    })
}

/// Opens the conversation on this server itself. Without `--local` this is
/// the default only while the owner allows it. A permission which cannot be
/// read or does not hold is reported and never replaced by another way.
fn run_local(
    printer: &Printer,
    home: &Path,
    profile: &str,
    asked: bool,
    instance: Option<&str>,
    operation: Option<Operation>,
) -> Result<(), String> {
    let language = crate::onboarding::setup_language(home)?;
    let say = |text: local_access::Text| text.show(language).to_owned();
    let permit = own::Permit::read(home, profile, language)?.ok_or_else(|| {
        say(if asked {
            local_access::text::OFF
        } else {
            local_access::text::NONE
        })
    })?;
    if instance.is_some_and(|instance| !permit.admits(instance)) {
        return Err(say(local_access::text::INSTANCE));
    }
    let operation = match operation {
        None => own::Operation::Interactive(artifact::selected),
        Some(Operation::Status) => own::Operation::Status,
        Some(Operation::History {
            before,
            item: None,
            part: None,
            follow,
        }) => own::Operation::History { before, follow },
        Some(Operation::Send {
            review,
            export: None,
            attach,
        }) if attach.is_empty() => own::Operation::Send {
            review,
            text: read_message()?,
        },
        Some(Operation::Receipt) => own::Operation::Receipt,
        Some(Operation::Acknowledge { review }) => own::Operation::Acknowledge { review },
        Some(_) => return Err(say(local_access::text::ONLY)),
    };
    own::run(printer, permit, operation)
}

/// Reply of the driver to exactly one [`Command`].
type Reply = Result<View, String>;

/// Driver source of the Assistant pane in the chat TUI. Every opened pane
/// gets its own thread and runtime; nothing is contacted before that.
pub(crate) struct AssistantSources {
    home: PathBuf,
    /// Last driver. The protected state admits one holder at a time.
    running: Mutex<Option<JoinHandle<()>>>,
}

impl AssistantSources {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            home,
            running: Mutex::new(None),
        }
    }
}

impl AssistantConnector for AssistantSources {
    fn open(
        &self,
        mut commands: mpsc::Receiver<Command>,
        views: mpsc::Sender<Reply>,
    ) -> Result<(), String> {
        let unavailable = || {
            let language = crate::onboarding::setup_language(&self.home).unwrap_or_default();
            issue_text(language, UNAVAILABLE).to_owned()
        };
        let mut running = self.running.lock().map_err(|_| unavailable())?;
        let previous = running.take();
        let home = self.home.clone();
        let driver = std::thread::Builder::new()
            .name("assistant-pane".into())
            .spawn(move || {
                // A pane closed just now may still hold the state lock.
                if let Some(previous) = previous {
                    let _ = previous.join();
                }
                // Without a runtime both channels close; the pane reports it.
                let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        // Closing the pane drops an outstanding call. An
                        // uncertain delivery stays recorded, never resent.
                        () = views.closed() => {}
                        () = session(&home, &mut commands, &views) => {}
                    }
                });
            })
            .map_err(|_| unavailable())?;
        *running = Some(driver);
        Ok(())
    }

    fn reader(&self) -> Option<DocumentReader> {
        Some(artifact::selected)
    }

    fn local(&self) -> Option<Arc<dyn harw_tui::hosted::local::LocalConnector>> {
        Some(local::Stores::beside(self.home.clone(), None))
    }
}

/// One configured server whose local enrollment was just verified.
struct Server {
    alias: String,
    /// Binding of alias, profile, device, pin and locator.
    review: String,
}

struct Servers {
    verified: Vec<Server>,
    /// Configured, but without a valid enrollment for this profile.
    failed: usize,
}

/// Reads only local state. No server and no assistant is contacted.
async fn servers(home: &Path, profile: &str) -> Result<Servers, String> {
    use crate::attach_cmd::{NodeRoute, Target, alias_store, target_from_record};
    let records = alias_store()?.list().map_err(|error| error.to_string())?;
    let mut found = Servers {
        verified: Vec::new(),
        failed: 0,
    };
    for record in &records {
        match target_from_record(record) {
            Ok(Target::Node {
                route: NodeRoute::OnionOnly,
                ..
            }) => {}
            // Local sockets and direct routes never carry an assistant.
            Ok(_) => continue,
            Err(_) => {
                found.failed += 1;
                continue;
            }
        }
        match discovery::scoped_source(home, &record.alias, DOMAIN).await {
            Ok((source, review)) if source.enrollment.profile == profile => {
                found.verified.push(Server {
                    alias: record.alias.clone(),
                    review,
                });
            }
            _ => found.failed += 1,
        }
    }
    Ok(found)
}

/// Next step while no server is open.
enum Next {
    Show(Box<View>),
    /// The picked enrollment is not the reviewed one any more.
    Changed,
    Connect(Server),
}

/// Several servers need a pick. A pick counts only for the exact enrollment
/// that was on display.
fn next_step(language: harw_config::UiLanguage, found: Servers, command: &Command) -> Next {
    if let Command::Server { alias, review } = command {
        let picked = found
            .verified
            .into_iter()
            .find(|server| server.alias == *alias && server.review == *review);
        return picked.map_or(Next::Changed, Next::Connect);
    }
    let Servers {
        mut verified,
        failed,
    } = found;
    if verified.len() == 1
        && !matches!(command, Command::Servers)
        && let Some(only) = verified.pop()
    {
        return Next::Connect(only);
    }
    let label = |key: &str, english: &'static str| harw_tui::i18n::tr_for(language, key, english);
    let mut view = View::default();
    if failed > 0 {
        view.rows.push(harw_tui::i18n::tr_args_for(
            language,
            "commands.assistant.server_unavailable",
            "{count} configured server(s) could not be verified on this device.",
            &[("count", &failed.to_string())],
        ));
    }
    if verified.is_empty() {
        view.title = label("commands.assistant.title", "Assistant").into();
        view.rows.push(
            label(
                "commands.assistant.setup",
                "No Assistant is set up on this device. Pair it with the coordinator using harw attach --pair, then check access with harw uia discover --host ALIAS.",
            )
            .into(),
        );
        view.status = label(
            "commands.assistant.compact",
            "F1 Inbox · F2 Choose · F5 Chat · Ctrl+Q Close",
        )
        .into();
    } else {
        view.title = label("commands.assistant.servers", "Choose an Assistant server").into();
        view.status = label("personal.choose_keys", "↑↓ Select · Enter Open").into();
    }
    view.options = verified
        .into_iter()
        .map(|server| OptionRow {
            label: server.alias.clone(),
            command: Command::Server {
                alias: server.alias,
                review: server.review,
            },
            confirmation: None,
        })
        .collect();
    Next::Show(Box::new(view))
}

/// Serves one pane until its channels close. The list of servers is read
/// again before every connection.
async fn session(home: &Path, commands: &mut mpsc::Receiver<Command>, views: &mpsc::Sender<Reply>) {
    let language = crate::onboarding::setup_language(home).unwrap_or_default();
    let profile = harw_home::active_profile_name(home);
    let mut pending = commands.recv().await;
    while let Some(command) = pending {
        let reply = match servers(home, &profile).await {
            Ok(found) => {
                let several = found.verified.len() > 1;
                match next_step(language, found, &command) {
                    Next::Show(view) => Ok(*view),
                    Next::Changed => Err(CHANGED.to_owned()),
                    Next::Connect(server) => {
                        match Chat::connect(home, &profile, &server.alias, None).await {
                            Ok(mut chat) if chat.store.binding() == server.review => {
                                chat.servers = several;
                                // The chat ends here and releases the state lock.
                                pending = chat.drive(Some(Command::Open), commands, views).await;
                                continue;
                            }
                            Ok(_) => Err(CHANGED.to_owned()),
                            Err(error) => Err(error),
                        }
                    }
                }
            }
            Err(error) => Err(error),
        };
        let reply = reply.map_err(|error| issue_text(language, &error).to_owned());
        if views.send(reply).await.is_err() {
            return;
        }
        pending = commands.recv().await;
    }
}

struct Report {
    view: View,
    json: Value,
    cli_notes: Vec<String>,
}

/// What is known about the named conversations of the selected assistant. The
/// active one and its open receipt are in the protected state.
#[derive(Default)]
struct Threads {
    /// `None` while the host has not answered.
    offered: Option<bool>,
    /// The host was asked once for this selection.
    asked: bool,
    writable: bool,
    /// ID and name of every listed conversation.
    names: Vec<(String, String)>,
    page: Option<ThreadPage>,
    /// The last conversation of this instance was already reopened.
    opened: Option<AssistantInstanceKey>,
}

/// The page of a named conversation on display. It holds no cursor, because
/// one ends with its visit.
struct ThreadPage {
    messages: Vec<AssistantHistoryMessage>,
    /// Part on display for each message, beginning with 1.
    parts: Vec<u16>,
}

struct Chat {
    home: PathBuf,
    language: harw_config::UiLanguage,
    source: Arc<PinnedSource>,
    client: AssistantPresentationClient,
    store: Store,
    initial: Option<String>,
    selection: PersonalUiaSelection,
    permissions: Option<AssistantPermissionsReply>,
    permission_start: Option<Instant>,
    valid_until: Option<Instant>,
    history: Option<history::Visit>,
    inbox_snapshot: Option<harwness_sdk::AssistantInboxReply>,
    completed: Option<AssistantSubmitReceipt>,
    preview: Option<AssistantCycleConfirmation>,
    /// Read-only tracking is opt-in and limited to this interactive session.
    following: Option<String>,
    /// Last known work state and the entry followed in this session.
    work: activity::WorkView,
    defense: slots::DefenseState,
    topics: slots::TopicsState,
    watches: slots::WatchesState,
    policy: slots::PolicyState,
    work_control: slots::WorkControlState,
    proposals: slots::ProposalsState,
    copy: slots::TranscriptState,
    sessions: slots::SessionsState,
    memory_profile: slots::MemoryProfileState,
    remember: slots::RememberState,
    attachments: slots::AttachmentsState,
    /// Live view of the selected conversation.
    live: submit::Live,
    threads: Threads,
    /// Projects of the selected assistant with their own memory.
    projects: slots::ProjectsState,
    /// Whether the host lists the tools of the selected assistant.
    capabilities: slots::CapabilitiesState,
    /// The caller manages several servers and takes over a server change.
    servers: bool,
}

fn issue_text(language: harw_config::UiLanguage, error: &str) -> &str {
    let label = |key: &str, english: &'static str| harw_tui::i18n::tr_for(language, key, english);
    match error {
        activity::REFERENCE => label(
            "personal.job_required",
            "Select a current, private owner-approved job reference first.",
        ),
        activity::LOST => label(
            "personal.job_lost",
            "Admission unconfirmed. Check the saved job status before any retry.",
        ),
        NOT_SELECTED => label("personal.not_selected", "Select a personal UIA first."),
        CHANGED => label(
            "personal.changed",
            "The reviewed view changed. Reopen the selection or history.",
        ),
        UNAVAILABLE => label(
            "personal.unavailable",
            "Access or connection to this UIA is unavailable.",
        ),
        UNCERTAIN => label(
            "personal.uncertain",
            "Delivery unconfirmed. Check the receipt and history. No automatic retry.",
        ),
        _ => error,
    }
}

impl Chat {
    fn label(&self, key: &str, english: &'static str) -> &'static str {
        harw_tui::i18n::tr_for(self.language, key, english)
    }

    fn issue<'a>(&self, error: &'a str) -> &'a str {
        issue_text(self.language, error)
    }

    fn translated(&self, key: &str, english: &str, args: &[(&str, &str)]) -> String {
        harw_tui::i18n::tr_args_for(self.language, key, english, args)
    }

    async fn connect(
        home: &Path,
        profile: &str,
        alias: &str,
        initial: Option<String>,
    ) -> Result<Self, String> {
        let (source, binding) = discovery::scoped_source(home, alias, DOMAIN).await?;
        if source.enrollment.profile != profile {
            return Err(CHANGED.into());
        }
        let store = Store::open(&source.enrollment.profile_dir, binding)?;
        slots::sweep_elsewhere(
            home,
            profile,
            &source.enrollment.profile_dir,
            store.binding(),
        )
        .await;
        let client = discovery::client(&source).await?;
        Ok(Self {
            home: home.to_owned(),
            language: crate::onboarding::setup_language(home)?,
            source,
            client,
            store,
            initial,
            selection: PersonalUiaSelection::default(),
            permissions: None,
            permission_start: None,
            valid_until: None,
            history: None,
            inbox_snapshot: None,
            completed: None,
            preview: None,
            following: None,
            work: activity::WorkView::default(),
            defense: slots::DefenseState::default(),
            topics: slots::TopicsState::default(),
            watches: slots::WatchesState::default(),
            policy: slots::PolicyState::default(),
            work_control: slots::WorkControlState::default(),
            proposals: slots::ProposalsState::default(),
            copy: slots::TranscriptState::default(),
            sessions: slots::SessionsState::default(),
            memory_profile: slots::MemoryProfileState::default(),
            remember: slots::RememberState::default(),
            attachments: slots::AttachmentsState::default(),
            live: submit::Live::default(),
            threads: Threads::default(),
            projects: slots::ProjectsState::default(),
            capabilities: slots::CapabilitiesState::default(),
            servers: false,
        })
    }

    async fn verify(&self) -> Result<(), String> {
        discovery::verify(&self.source).await?;
        self.store.check()
    }

    fn selected(&self) -> Result<&Snapshot, String> {
        if self
            .valid_until
            .is_some_and(|until| Instant::now() >= until)
        {
            return Err(CHANGED.into());
        }
        self.selection
            .presentation()
            .ok_or_else(|| NOT_SELECTED.to_owned())
    }

    fn require(&self, capability: Capability) -> Result<&Snapshot, String> {
        let row = self.selected()?;
        // Old presentation carriers advertise only Discover and read access.
        // Optional rights can be checked solely on their own live visit.
        if self
            .permissions
            .as_ref()
            .is_some_and(|p| !p.capabilities.contains(&capability))
            || (matches!(
                capability,
                Capability::ReadConversation | Capability::Discover
            ) && !row.capabilities.contains(&capability))
            || (capability == Capability::SendMessage
                && row.availability != AssistantAvailability::Available)
        {
            return Err(UNAVAILABLE.into());
        }
        Ok(row)
    }

    /// The permissions projection and a dedicated reader must describe the
    /// same generation. A fresh grant needs a new review even if all displayed
    /// choices are unchanged.
    fn require_grant(&self, revision: std::num::NonZeroU64) -> Result<(), String> {
        self.selected()?;
        if self
            .permissions
            .as_ref()
            .is_some_and(|p| p.grant_revision != revision)
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    fn retire(&mut self) {
        self.selection.clear();
        self.permissions = None;
        self.permission_start = None;
        self.valid_until = None;
        self.history = None;
        self.inbox_snapshot = None;
        self.completed = None;
        self.preview = None;
        self.following = None;
        self.work = activity::WorkView::default();
        self.defense = slots::DefenseState::default();
        self.topics = slots::TopicsState::default();
        self.watches = slots::WatchesState::default();
        self.policy = slots::PolicyState::default();
        self.work_control.retire();
        self.proposals.retire();
        self.sessions = slots::SessionsState::default();
        self.memory_profile = slots::MemoryProfileState::default();
        // An unconfirmed request has to survive.
        self.remember.retire();
        self.attachments.retire();
        self.live = submit::Live::default();
        // A changed grant is no reason to leave the conversation on display.
        self.threads = Threads {
            opened: self.threads.opened.take(),
            ..Threads::default()
        };
        self.projects.retire();
        self.capabilities = slots::CapabilitiesState::default();
    }

    /// The active named conversation. `None` is the main one.
    fn thread(&self) -> Option<ThreadId> {
        self.store.state().current().ok()?.thread.clone()
    }

    /// Shows another conversation. Its open receipt comes back, and that of the
    /// former one waits.
    fn enter_thread(&mut self, thread: Option<ThreadId>) -> Result<(), String> {
        if self.thread() == thread {
            return Ok(());
        }
        self.store.edit(|state| {
            state.current_mut()?.enter(thread);
            Ok(())
        })?;
        self.history = None;
        self.inbox_snapshot = None;
        self.threads.page = None;
        self.completed = None;
        self.live.forget_text();
        self.live.notice = None;
        Ok(())
    }

    async fn directory(&self) -> Result<Vec<Snapshot>, String> {
        self.copy_request_started();
        self.verify().await?;
        discovery::snapshots(
            async || self.verify().await,
            async |request: harwness_sdk::DiscoveryRequest| {
                self.client.discover(&request).await.map_err(|error| {
                    self.copy_refused(&error, None);
                    UNAVAILABLE.to_owned()
                })
            },
        )
        .await
    }

    async fn refresh(&mut self, choice: Option<(&str, &str)>) -> Result<Vec<Snapshot>, String> {
        let rows = self.directory().await?;
        self.store.edit(|state| state.reconcile(&rows))?;
        self.sweep_copies(&rows)?;
        let initial = self.initial.take();
        let picked =
            if let Some((id, review)) = choice.or_else(|| initial.as_deref().map(|id| (id, ""))) {
                let item = rows
                    .iter()
                    .find(|row| row.instance.key.instance_id.as_str() == id)
                    .ok_or(NOT_SELECTED)?;
                if !review.is_empty() && review != selection_review(item)? {
                    return Err(CHANGED.into());
                }
                Some(item)
            } else {
                rows.iter()
                    .find(|row| Some(&row.instance.key) == self.store.state().selected())
            };
        let Some(picked) = picked else {
            self.retire();
            self.settle_copy(&rows)?;
            return Ok(rows);
        };
        self.verify().await?;
        let next = self
            .client
            .presentation(&picked.instance)
            .await
            .map_err(|error| {
                self.copy_refused(&error, Some(picked));
                UNAVAILABLE
            })?;
        self.verify().await?;
        if next.instance != picked.instance
            || next.definition != picked.definition
            || next.display_name != picked.display_name
            || next.config_revision != picked.config_revision
        {
            return Err(CHANGED.into());
        }
        let mut authority = PersonalUiaSelection::default();
        authority.select(next.clone()).map_err(|_| CHANGED)?;
        let request_start = Instant::now();
        let reply = self.client.permissions(&authority).await;
        if let Err(
            error @ harwness_sdk::SdkError::RemoteCall(
                harwness_sdk::RemoteCallErrorKind::AuthorityRevoked,
            ),
        ) = &reply
        {
            self.copy_refused(error, Some(picked));
        }
        let permissions = optional(reply)?;
        let valid_until = permissions
            .as_ref()
            .map(|p| projection_deadline(request_start, p.checked_at, p.expires_at))
            .transpose()?;
        if let Some(ref grants) = permissions {
            grants.operator_routes(&next).map_err(|_| CHANGED)?;
        }
        self.verify().await?;
        self.store.edit(|state| {
            state.select(&next)?;
            if permissions
                .as_ref()
                .is_some_and(|p| !p.capabilities.contains(&Capability::ObserveActivity))
            {
                state.current_mut()?.watch = None;
            }
            Ok(())
        })?;
        let same = self.selection.presentation().is_some_and(|old| {
            old.instance == next.instance
                && old.definition == next.definition
                && old.config_revision == next.config_revision
                && old.display_name == next.display_name
                && old.capabilities == next.capabilities
                && old.availability == next.availability
                && self.permissions.as_ref().map(|p| p.grant_revision)
                    == permissions.as_ref().map(|p| p.grant_revision)
        });
        if same {
            let ticket = self.selection.begin_refresh().ok_or(CHANGED)?;
            let result = self.selection.refresh(ticket, next).map_err(|_| CHANGED)?;
            if result != PersonalUiaUpdate::Applied {
                return Err(CHANGED.into());
            }
        } else {
            self.retire();
            self.selection.select(next).map_err(|_| CHANGED)?;
        }
        self.permission_start = permissions.as_ref().map(|_| request_start);
        self.permissions = permissions;
        self.valid_until = valid_until;
        self.settle_copy(&rows)?;
        Ok(rows)
    }

    fn chooser(&self, rows: &[Snapshot]) -> Result<Report, String> {
        let mut view = View {
            title: self
                .label("personal.choose", "Choose a personal UIA")
                .into(),
            subtitle: self.source.alias.clone(),
            status: self
                .label("personal.choose_keys", "↑↓ Select · Enter Open")
                .into(),
            ..View::default()
        };
        if rows.is_empty() {
            view.rows.push(
                self.label(
                    "personal.none",
                    "No personal UIA is visible on this device.",
                )
                .into(),
            );
        }
        for item in rows {
            let instance = item.instance.key.instance_id.as_str().to_owned();
            let mark = if self.store.state().selected() == Some(&item.instance.key) {
                format!(" · {}", self.label("personal.selected", "Selected"))
            } else {
                String::new()
            };
            view.options.push(OptionRow {
                label: format!(
                    "{} · {} · {}{mark}",
                    item.display_name,
                    instance,
                    self.availability(item.availability)
                ),
                command: Command::Select {
                    instance,
                    review: selection_review(item)?,
                },
                confirmation: None,
            });
        }
        if self.servers {
            view.options.push(OptionRow {
                label: self
                    .label("commands.assistant.other_server", "Choose another server")
                    .into(),
                command: Command::Servers,
                confirmation: None,
            });
        }
        Ok(Report {
            view,
            cli_notes: Vec::new(),
            json: json!({"selected": false}),
        })
    }

    fn report(&self, label: &str, data: Value) -> Result<Report, String> {
        let selected = self.selected()?;
        let id = selected.instance.key.instance_id.as_str();
        let unread = selected.unread_count.map_or_else(String::new, |n| {
            format!(
                " · {}",
                self.translated(
                    "personal.unread",
                    "{count} unread",
                    &[("count", &n.to_string())]
                )
            )
        });
        let header = self.slot_header();
        let slot = self.store.state().current()?;
        let pending = slot.pending.is_some();
        let conversation = slot
            .thread
            .as_ref()
            .map(|thread| thread.as_str().to_owned());
        let view = View {
            title: format!("{} · {label}", selected.display_name),
            assistant: Some(selected.display_name.clone()),
            threads: self.threads.offered == Some(true) || conversation.is_some(),
            conversation: conversation.clone(),
            removal_review: Some(self.removal_review()?),
            valid_until: self.valid_until,
            subtitle: format!(
                "{id} · {} · {} · v{}{unread}{header}",
                self.source.alias,
                self.availability(selected.availability),
                selected.config_revision
            ),
            status: if pending {
                self.label("personal.pending", "Pending delivery · F7 Check receipt")
                    .into()
            } else {
                String::new()
            },
            ..View::default()
        };
        let mut report = Report {
            view,
            cli_notes: Vec::new(),
            json: json!({
                "version": 1, "scope": "personal_remote", "host": self.source.alias,
                "instance_id": id, "display_name": selected.display_name,
                "availability": selected.availability, "config_revision": selected.config_revision,
                "coordinator_epoch": selected.instance.coordinator.epoch, "unread_count": selected.unread_count,
                "pending": pending, "data": data,
            }),
        };
        if let Some(thread) = conversation {
            report.json["thread"] = json!(thread);
        }
        Ok(report)
    }

    async fn cli(&mut self, operation: Operation) -> Result<Report, String> {
        if matches!(operation, Operation::Select | Operation::Forget { .. })
            && self.initial.is_none()
        {
            return Err("Für diese Aktion ist --instance erforderlich.".into());
        }
        if matches!(operation, Operation::Forget { confirm: false }) {
            return Err("Lokales Entfernen mit --confirm bestätigen.".into());
        }
        self.refresh(None).await?;
        self.selected()?;
        // One command alone always means the main conversation.
        self.enter_thread(None)?;
        match operation {
            Operation::Draft { .. } => return Err(CHANGED.into()),
            Operation::Select | Operation::Status => self.info(),
            Operation::SuggestNote {
                item,
                review,
                confirm,
            } => self.suggest_note(item, review, confirm).await,
            Operation::Inbox => self.inbox(None).await,
            Operation::MarkRead { review } => self.inbox(Some(&review)).await,
            Operation::Notices {
                unread,
                after,
                review,
            } => {
                self.domain(Domain::Notices(notices::Action::Page {
                    after,
                    unread_only: unread,
                    review,
                }))
                .await
            }
            Operation::NoticeAck {
                id,
                revision,
                review,
            } => {
                self.domain(Domain::Notices(notices::Action::Acknowledge {
                    id,
                    revision,
                    review,
                }))
                .await
            }
            Operation::History {
                before, item, part, ..
            } => {
                let mut report = self
                    .history(before.as_deref(), item.as_deref(), part)
                    .await?;
                self.load_attachments(&mut report).await;
                self.load_proposals(&mut report, false).await;
                Ok(report)
            }
            Operation::Send {
                review,
                export,
                attach,
            } => {
                let body = read_message()?;
                let mut report = if attach.is_empty() {
                    self.submit(&body, &review, export.as_deref()).await?
                } else {
                    self.submit_attached(&body, &review, export.as_deref(), &attach)
                        .await?
                };
                self.after_remember(&body, &mut report).await;
                Ok(report)
            }
            Operation::Receipt => self.lookup().await,
            Operation::Acknowledge { review } => self.acknowledge(&review),
            Operation::Setup => self.setup().await,
            Operation::Notebook(arguments) => self.notebook_cli(arguments).await,
            Operation::Settings => self.settings(None).await,
            Operation::Apply { index, review } => self.settings(Some((index, &review))).await,
            Operation::Persona => self.persona().await,
            Operation::Lifecycle => self.lifecycle(None).await,
            Operation::Pause { review } => {
                self.lifecycle(Some((true, &[LifecycleScope::Instance], &review)))
                    .await
            }
            Operation::Resume { review } => {
                self.lifecycle(Some((false, &[LifecycleScope::Instance], &review)))
                    .await
            }
            Operation::PauseWork { review } => {
                self.lifecycle(Some((true, &[LifecycleScope::Work], &review)))
                    .await
            }
            Operation::ResumeWork { review } => {
                self.lifecycle(Some((false, &[LifecycleScope::Work], &review)))
                    .await
            }
            Operation::Watch { kind, reference } => self.watch(kind, &reference).await,
            Operation::Activity { .. } => self.activity().await,
            Operation::Tasks(args) => self.work(args.action()).await,
            Operation::Contact(arguments) => {
                self.domain(Domain::Contact(arguments.action()?)).await
            }
            Operation::Topics(arguments) => self.domain(Domain::Topics(arguments.action()?)).await,
            Operation::Watches(arguments) => {
                self.domain(Domain::Watches(arguments.action()?)).await
            }
            Operation::Policy(arguments) => self.domain(Domain::Policy(arguments.action()?)).await,
            Operation::Approvals(arguments) => {
                self.domain(Domain::Approvals(arguments.action()?)).await
            }
            Operation::Work(arguments) => {
                self.domain(Domain::WorkControl(arguments.action()?)).await
            }
            Operation::Proposals(arguments) => self.proposals_cli(arguments).await,
            Operation::OfflineCopy(arguments) => {
                self.domain(Domain::Transcript(arguments.action())).await
            }
            Operation::Sessions(arguments) => {
                // Without the probe no function is known yet.
                self.probe_sessions().await?;
                self.domain(Domain::Sessions(arguments.action()?)).await
            }
            Operation::Remember(arguments) => {
                // Without the probe no function is known yet.
                self.probe_remember().await?;
                self.domain(Domain::Remember(arguments.action()?)).await
            }
            Operation::Results(arguments) => {
                self.domain(Domain::ResultDecision(arguments.action()?))
                    .await
            }
            Operation::Assigned => self.assigned().await,
            Operation::Endpoints { review } => self.endpoints(review.as_deref()).await,
            Operation::Learning(args) => self.learning(args.command(), None).await,
            Operation::Memory(args) => self.memory_cli(args).await,
            Operation::Planning(args) => {
                let (action, review) = args.command()?;
                self.planning(action, review.as_deref()).await
            }
            Operation::Scheduling(args) => {
                let (action, review) = args.command()?;
                self.scheduling(action, review.as_deref(), None).await
            }
            Operation::Automation(args) => {
                let (action, review) = args.command()?;
                self.automation(action, review.as_deref(), None).await
            }
            Operation::Outreach(args) => {
                let (action, review) = args.command()?;
                self.outreach(action, review.as_deref()).await
            }
            Operation::Forget { .. } => self.forget(),
        }
    }

    fn removal_review(&self) -> Result<String, String> {
        let slot = self.store.state().current()?;
        let main = (
            "harw.cli.personal.forget.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            &slot.pending,
            &slot.watch,
        );
        if slot.thread.is_none() && slot.resting.is_empty() {
            return digest(&main);
        }
        // The receipts of the other conversations are removed as well.
        digest(&(main, &slot.thread, &slot.resting))
    }

    fn forget(&mut self) -> Result<Report, String> {
        self.selected()?;
        self.erase_copy()?;
        self.store.edit(|state| {
            state.forget();
            Ok(())
        })?;
        self.retire();
        Ok(Report {
            cli_notes: Vec::new(),
            view: View {
                title: self
                    .label(
                        "personal.removed",
                        "Local selection and recovery data removed.",
                    )
                    .into(),
                ..View::default()
            },
            json: json!({"selected": false, "local_state_removed": true}),
        })
    }

    async fn interactive(mut self) -> Result<(), String> {
        let (sender, mut commands) = tokio::sync::mpsc::channel(1);
        let (views, replies) = tokio::sync::mpsc::channel(1);
        let language = self.language;
        let local = local::Stores::beside(self.home.clone(), None);
        let mut terminal = tokio::task::spawn_blocking(move || {
            harw_tui::hosted::personal::run_with_local(
                language,
                sender,
                replies,
                artifact::selected,
                local,
            )
        });
        let drive = async {
            let first = commands.recv().await;
            let _ = self.drive(first, &mut commands, &views).await;
        };
        tokio::select! {
            result = &mut terminal => result,
            () = drive => terminal.await,
        }
        .map_err(|_| "Terminalansicht ist beendet.".to_owned())?
    }

    /// Answers every command with one view until a channel closes. A send shows
    /// one more view while it runs.
    /// Returns a server change to a caller that manages several servers.
    async fn drive(
        &mut self,
        first: Option<Command>,
        commands: &mut mpsc::Receiver<Command>,
        views: &mpsc::Sender<Reply>,
    ) -> Option<Command> {
        let mut pending = first;
        while let Some(command) = pending {
            if self.servers && matches!(command, Command::Servers | Command::Server { .. }) {
                return Some(command);
            }
            let asked = slots::asked(&command);
            let result = match command {
                Command::Submit { text, review } => {
                    let choice = TurnChoice::default();
                    Box::pin(self.submit_shown(&text, &review, choice, commands, views)).await
                }
                // The facts belong to the general memory.
                Command::SubmitWithFacts { .. } if self.assistant_projects_shown().is_some() => {
                    Box::pin(self.assistant_projects_no_facts()).await
                }
                Command::SubmitChosen { ref facts, .. }
                    if !facts.is_empty() && self.assistant_projects_shown().is_some() =>
                {
                    Box::pin(self.assistant_projects_no_facts()).await
                }
                Command::SubmitWithFacts {
                    text,
                    facts,
                    review,
                } => {
                    let choice = TurnChoice::default();
                    Box::pin(
                        self.submit_with_facts(&text, &facts, &review, choice, commands, views),
                    )
                    .await
                }
                Command::SubmitChosen {
                    text,
                    facts,
                    choice,
                    review,
                } => {
                    if facts.is_empty() {
                        Box::pin(self.submit_shown(&text, &review, choice, commands, views)).await
                    } else {
                        Box::pin(
                            self.submit_with_facts(&text, &facts, &review, choice, commands, views),
                        )
                        .await
                    }
                }
                Command::Domain(Domain::Attachments(attachments::Action::Send(message))) => {
                    Box::pin(self.submit_files_shown(*message, commands, views)).await
                }
                command => self.execute(command).await,
            };
            let mut result = match result {
                Ok(mut view) => {
                    // A send ends with a page of its own.
                    self.assistant_projects_finish(&mut view);
                    Ok(view)
                }
                Err(error) => {
                    self.retire();
                    self.offline_view(asked, error)
                }
            };
            let activity = result
                .as_mut()
                .ok()
                .and_then(|view| self.activity_stream(view));
            // A followed job and the live reply share this wait.
            let live = match (&activity, &mut result) {
                (None, Ok(view)) if !self.assistant_projects_blocked() => self.live_stream(view),
                _ => None,
            };
            if views.send(result).await.is_err() {
                return None;
            }
            pending = match live {
                Some(live) => self.next_live(commands, live).await,
                None => self.next_command(commands, activity).await,
            };
        }
        None
    }

    async fn execute(&mut self, command: Command) -> Result<View, String> {
        if matches!(command, Command::Directory) {
            self.retire();
            let rows = self.directory().await?;
            self.store.edit(|state| state.reconcile(&rows))?;
            self.sweep_copies(&rows)?;
            self.verify().await?;
            return Ok(self.chooser(&rows)?.view);
        }
        let choice = match &command {
            Command::Select { instance, review } => Some((instance.as_str(), review.as_str())),
            _ => None,
        };
        if !matches!(command, Command::Confirm { .. }) {
            self.preview = None;
        }
        let rows = self.refresh(choice).await?;
        if self.selection.selected().is_none() {
            self.retire();
            return Ok(self.chooser(&rows)?.view);
        }
        // The list reads its own state. A slow probe would refuse the command.
        if !matches!(command, Command::Domain(Domain::WorkList(_))) {
            self.probe_work().await?;
        }
        if !matches!(
            command,
            Command::Domain(Domain::WorkList(_) | Domain::WorkControl(_) | Domain::Sessions(_))
        ) {
            self.probe_work_control().await?;
        }
        if !matches!(
            command,
            Command::Domain(Domain::WorkList(_) | Domain::WorkControl(_))
        ) {
            self.probe_sessions().await?;
        }
        // Best effort, once for each selection. The profile itself is read below.
        if !matches!(command, Command::Domain(_) | Command::Memory { .. }) {
            self.probe_memory_profile().await;
        }
        // Best effort, once for each selection. A chosen row of the tool list
        // needs the answer too.
        if !matches!(command, Command::Domain(_) | Command::Memory { .. })
            || matches!(command, Command::Domain(Domain::Capabilities(_)))
        {
            self.assistant_capabilities_probe().await;
        }
        if !matches!(command, Command::Domain(Domain::Threads(_))) {
            self.assistant_projects_reopen().await?;
        }
        if !matches!(
            command,
            Command::Domain(
                Domain::WorkList(_)
                    | Domain::WorkControl(_)
                    | Domain::Sessions(_)
                    | Domain::Threads(_)
            )
        ) {
            self.probe_remember().await?;
        }
        let sent = matches!(command, Command::Submit { .. });
        let mut result = match command {
            Command::Open | Command::Directory | Command::Select { .. } | Command::Latest => {
                if self.require(Capability::ReadConversation).is_ok() {
                    self.assistant_projects_latest().await?
                } else {
                    self.menu()?
                }
            }
            // The common read position belongs to the main conversation.
            Command::Inbox => {
                self.enter_thread(None)?;
                self.inbox(None).await?
            }
            Command::MarkRead { review } => {
                self.enter_thread(None)?;
                self.inbox(Some(&review)).await?
            }
            Command::Older if self.thread().is_some() => self.thread_older().await?,
            Command::Continue(index) if self.thread().is_some() => self.thread_more(index).await?,
            Command::Older => self.older().await?,
            Command::Continue(index) => self.more(index).await?,
            Command::Submit { text, review } => self.submit(&text, &review, None).await?,
            Command::Setup => self.setup().await?,
            Command::SetupRecheck { step } => self.setup_recheck(step).await?,
            Command::Notebook(request) => self.notebook(request).await?,
            Command::SuggestNote {
                item,
                review,
                confirm,
            } => self.suggest_note(item, review, confirm).await?,
            Command::EditNote(_)
            | Command::PickFact(_)
            | Command::AskSetup
            | Command::SubmitWithFacts { .. }
            | Command::SubmitChosen { .. }
            | Command::Servers
            | Command::Server { .. } => {
                return Err(CHANGED.into());
            }
            Command::Settings => self.settings(None).await?,
            Command::Apply { index, review } => self.settings(Some((index, &review))).await?,
            Command::Capabilities => self.menu()?,
            Command::Assigned => self.assigned().await?,
            Command::Endpoints { review } => self.endpoints(review.as_deref()).await?,
            Command::Learning { action, deadline } => self.learning(action, deadline).await?,
            Command::Memory { action, review } => self.memory(action, review.as_deref()).await?,
            Command::Planning { action, review } => {
                self.planning(action, review.as_deref()).await?
            }
            Command::Scheduling {
                action,
                review,
                source,
            } => self.scheduling(action, review.as_deref(), source).await?,
            Command::Automation {
                action,
                review,
                source,
            } => self.automation(action, review.as_deref(), source).await?,
            Command::Outreach { action, review } => {
                self.outreach(action, review.as_deref()).await?
            }
            Command::Persona => self.persona().await?,
            Command::Lifecycle => self.lifecycle(None).await?,
            Command::Transition { pause, review } => {
                // The checksum names which of the two offered changes this is.
                let scopes = [LifecycleScope::Instance, LifecycleScope::Work];
                self.lifecycle(Some((pause, &scopes, &review))).await?
            }
            Command::Receipt => {
                let mut report = self.lookup().await?;
                let slot = self.store.state().current()?;
                if slot.thread.is_some() && slot.pending.is_some() {
                    let text = threads::no_receipt(self.language);
                    report.view.rows.push(text.to_owned());
                }
                report
            }
            Command::Acknowledge { review } => self.acknowledge(&review)?,
            Command::Activity => {
                let mut report = self.activity().await?;
                self.offer_follow(&mut report)?;
                report
            }
            Command::FollowActivity { enable, review } => {
                self.set_following(enable, review)?;
                self.history(None, None, None).await?
            }
            Command::Preview => self.preview().await?,
            Command::Confirm { review } => self.confirm(&review).await?,
            Command::WithdrawSelection { review } => {
                if self.removal_review()? != review {
                    return Err(CHANGED.into());
                }
                self.forget()?
            }
            Command::Domain(command) => Box::pin(self.domain(command)).await?,
        };
        self.assistant_projects_complete(&mut result);
        self.load_attachments(&mut result).await;
        self.load_proposals(&mut result, sent).await;
        self.decorate(&mut result);
        self.verify().await?;
        Ok(result.view)
    }
}

// Do not compare clocks on different devices. Charge the whole round trip
// against the coordinator-reported lifetime. A grant until revoked ends at
// Timestamp::MAX, which stays far in the future here. The live check with the
// host decides about a revocation.
fn projection_deadline(
    start: Instant,
    checked: jiff::Timestamp,
    expiry: jiff::Timestamp,
) -> Result<Instant, String> {
    let elapsed = Duration::try_from(expiry.duration_since(checked)).map_err(|_| CHANGED)?;
    start
        .checked_add(elapsed)
        .filter(|until| Instant::now() < *until)
        .ok_or_else(|| CHANGED.into())
}

// A legacy server can decline an optional feature. An explicit revocation,
// invalid response or authority change retires the whole projection.
fn optional<T>(reply: Result<T, harwness_sdk::SdkError>) -> Result<Option<T>, String> {
    use harwness_sdk::{RemoteCallErrorKind as Kind, SdkError};
    match reply {
        Ok(value) => Ok(Some(value)),
        Err(SdkError::RemoteCall(
            Kind::AuthorityRevoked
            | Kind::AssistantCoordinatorChanged
            | Kind::NotFound
            | Kind::AssistantNameChanged
            | Kind::Protocol,
        )) => Err(CHANGED.into()),
        Err(
            SdkError::RemoteConnect(e)
            | SdkError::Rollover(harwness_sdk::RolloverFailure::Connect(e)),
        ) if matches!(
            e.kind(),
            harwness_sdk::RemoteConnectErrorKind::AuthorityRevoked
                | harwness_sdk::RemoteConnectErrorKind::PinMismatch
                | harwness_sdk::RemoteConnectErrorKind::UnknownPeer
        ) =>
        {
            Err(CHANGED.into())
        }
        // Old peers can decline an optional feature at negotiation. A
        // managed carrier that failed its durable rollover proof is unsafe
        // even for another feature on the same enrollment.
        Err(SdkError::Rollover(harwness_sdk::RolloverFailure::Connect(_)))
        | Err(SdkError::RemoteConnect(_))
        | Err(SdkError::RemoteCall(Kind::Transport | Kind::Busy | Kind::AuthorityDenied)) => {
            Ok(None)
        }
        Err(_) => Err(CHANGED.into()),
    }
}

fn digest(value: &impl Serialize) -> Result<String, String> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| CHANGED)?);
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn selection_review(row: &Snapshot) -> Result<String, String> {
    digest(&(
        "harw.cli.selected.v1",
        &row.instance,
        &row.definition,
        row.config_revision,
        &row.display_name,
        &row.capabilities,
    ))
}

impl Chat {
    fn availability(&self, value: AssistantAvailability) -> &'static str {
        match value {
            AssistantAvailability::Available => self.label("personal.available", "Available"),
            AssistantAvailability::Connecting => self.label("personal.connecting", "Connecting"),
            AssistantAvailability::Offline => self.label("personal.offline", "Offline"),
        }
    }
}

fn read_message() -> Result<Zeroizing<String>, String> {
    const LIMIT: usize = harwness_sdk::MAX_ASSISTANT_SUBMIT_TEXT_BYTES;
    const ERROR: &str = "Erwartet UTF-8-Text über stdin mit höchstens 4096 Bytes.";
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(ERROR.into());
    }
    let mut body = Zeroizing::new(String::new());
    stdin
        .lock()
        .take((LIMIT + 1) as u64)
        .read_to_string(&mut body)
        .map_err(|_| ERROR)?;
    if body.len() > LIMIT || body.trim().is_empty() {
        return Err(ERROR.into());
    }
    Ok(body)
}

#[cfg(test)]
mod server_tests {
    use super::*;
    use harw_config::UiLanguage;

    fn found(names: &[&str], failed: usize) -> Servers {
        Servers {
            verified: names
                .iter()
                .map(|name| Server {
                    alias: (*name).to_owned(),
                    review: format!("binding-{name}"),
                })
                .collect(),
            failed,
        }
    }

    fn step(names: &[&str], failed: usize, command: &Command) -> Next {
        next_step(UiLanguage::English, found(names, failed), command)
    }

    #[test]
    fn a_single_verified_server_opens_and_several_need_a_pick() {
        assert!(matches!(
            step(&["one"], 2, &Command::Open),
            Next::Connect(server) if server.alias == "one"
        ));
        for (names, command) in [
            (&["one", "two"][..], Command::Open),
            (&["one"][..], Command::Servers),
        ] {
            let view = match step(names, 0, &command) {
                Next::Show(view) => *view,
                _ => View::default(),
            };
            assert!(view.assistant.is_none());
            assert_eq!(view.options.len(), names.len());
            assert!(matches!(
                &view.options[0].command,
                Command::Server { alias, review }
                    if alias == "one" && review == "binding-one"
            ));
        }
    }

    #[test]
    fn a_pick_counts_only_for_the_reviewed_enrollment() {
        let pick = |review: &str| Command::Server {
            alias: "two".into(),
            review: review.into(),
        };
        assert!(matches!(
            step(&["one", "two"], 0, &pick("binding-two")),
            Next::Connect(server) if server.alias == "two"
        ));
        for (names, review) in [
            (&["one", "two"][..], "older"),
            (&["one"][..], "binding-two"),
        ] {
            assert!(matches!(step(names, 0, &pick(review)), Next::Changed));
        }
    }

    #[test]
    fn unverified_servers_are_not_reported_as_missing() {
        let rows = |failed| match step(&[], failed, &Command::Open) {
            Next::Show(view) => {
                // Only the pane shows this view; it cannot quit the program.
                assert!(view.status.ends_with("Ctrl+Q Close"), "{}", view.status);
                view.rows
            }
            _ => Vec::new(),
        };
        assert_eq!(rows(0).len(), 1);
        let failed = rows(3);
        assert_eq!(failed.len(), 2);
        assert!(failed[0].starts_with("3 configured"), "{failed:?}");
    }
}

#[cfg(test)]
mod notice_command_tests {
    use super::*;
    use crate::cli::{Cli, Command as RootCommand, UiaAction};
    use clap::Parser as _;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(
            ["harw", "uia", "chat", "--host", "studio"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    }

    fn operation(args: &[&str]) -> Result<Operation, Box<dyn std::error::Error>> {
        let Some(RootCommand::Uia { action }) = parse(args)?.command else {
            return Err("Missing action".into());
        };
        let UiaAction::Chat(ChatArgs {
            operation: Some(operation),
            ..
        }) = action
        else {
            return Err("Missing operation".into());
        };
        Ok(operation)
    }

    #[test]
    fn notices_pages_need_the_review_of_the_page_before() -> TestResult {
        assert!(parse(&["notices"]).is_ok());
        assert!(parse(&["notices", "--unread"]).is_ok());
        let next = operation(&["notices", "--after", "c", "--review", "t", "--unread"])?;
        assert!(matches!(
            next,
            Operation::Notices {
                unread: true,
                after: Some(after),
                review: Some(review),
            } if after == "c" && review == "t"
        ));
        assert!(parse(&["notices", "--after", "c"]).is_err());
        Ok(())
    }

    #[test]
    fn notice_ack_binds_one_reviewed_notice() -> TestResult {
        let ack = operation(&[
            "notice-ack",
            "--id",
            "n",
            "--revision",
            "1",
            "--review",
            "t",
        ])?;
        assert!(matches!(
            ack,
            Operation::NoticeAck { id, revision: 1, review } if id == "n" && review == "t"
        ));
        for args in [
            &["notice-ack", "--revision", "1", "--review", "t"][..],
            &["notice-ack", "--id", "n", "--review", "t"][..],
            &["notice-ack", "--id", "n", "--revision", "1"][..],
            &[
                "notice-ack",
                "--id",
                "n",
                "--revision",
                "x",
                "--review",
                "t",
            ][..],
        ] {
            assert!(parse(args).is_err());
        }
        Ok(())
    }

    #[test]
    fn work_contact_results_and_automation_have_their_own_commands() -> TestResult {
        assert!(matches!(
            operation(&["activity"])?,
            Operation::Activity { follow: false }
        ));
        assert!(matches!(
            operation(&["activity", "--follow"])?,
            Operation::Activity { follow: true }
        ));
        assert!(matches!(
            operation(&["tasks", "--state", "waiting"])?,
            Operation::Tasks(_)
        ));
        assert!(parse(&["tasks", "--work", "h", "--state", "running"]).is_err());
        assert!(matches!(operation(&["contact"])?, Operation::Contact(_)));
        // A change always names the page or preview it was decided on.
        assert!(parse(&["contact", "--contact-mode", "personal"]).is_err());
        // Its value must not reach the global option --mode.
        let change = ["contact", "--contact-mode", "personal", "--review", "t"];
        assert!(matches!(operation(&change)?, Operation::Contact(_)));
        assert!(matches!(
            operation(&["results", "list"])?,
            Operation::Results(_)
        ));
        assert!(matches!(
            operation(&["automation", "inspect"])?,
            Operation::Automation(_)
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
