//! The CLI and standalone full-screen client share one authenticated route.
//! No ordinary coding session, private room or local model is opened here.

mod activity;
mod artifact;
mod assigned;
mod history;
mod inbox;
mod info;
mod notebook;
mod owner;
mod setup;
mod store;
mod submit;

use std::{
    io::{IsTerminal as _, Read as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_tui::hosted::personal::{Command, OptionRow, View};
use harwness_sdk::{
    AssistantAvailability, AssistantCapability as Capability, AssistantCycleConfirmation,
    AssistantPermissionsReply, AssistantPresentationClient,
    AssistantPresentationSnapshot as Snapshot, AssistantSubmitReceipt, PersonalUiaSelection,
    PersonalUiaUpdate,
};
use serde::Serialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{PinnedSource, discovery};
use crate::{cli::GlobalArgs, output::Printer};
use store::Store;

const NOT_SELECTED: &str = "Persönliche UIA zuerst mit --instance oder in der Auswahl festlegen.";
const CHANGED: &str = "Die geprüfte Ansicht hat sich geändert. Auswahl oder Verlauf erneut öffnen.";
const UNAVAILABLE: &str = "Keine aktuelle Freigabe oder Verbindung zu dieser persönlichen UIA.";
const UNCERTAIN: &str =
    "Versand unbestätigt. Beleg prüfen und Verlauf laden. Keine automatische Wiederholung.";

#[derive(Debug, Args)]
pub struct ChatArgs {
    /// Eingerichteter Onion-Alias des freigegebenen Koordinators.
    #[arg(long, value_name = "ALIAS")]
    host: String,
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
    /// Prüft die Kontaktregeln der aktuellen Assistenz.
    Outreach(owner::Outreach),
    /// Zeigt den gemeinsamen Lesestand mit der neuesten Seite.
    Inbox,
    /// Markiert den geprüften Verlauf auf den eigenen Geräten als gelesen.
    MarkRead {
        #[arg(long)]
        review: String,
    },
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
    /// Pausiert diese Instanz nach eigener, zeitlich begrenzter Owner-Freigabe.
    Pause {
        #[arg(long)]
        review: String,
    },
    /// Setzt genau die zuletzt geprüfte pausierte Instanz fort.
    Resume {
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
    Activity,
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
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| UNAVAILABLE)?;
    runtime.block_on(async {
        let mut chat = Chat::connect(&home, &profile, &args.host, args.instance).await?;
        let Some(operation) = operation else {
            return chat.interactive().await;
        };
        let mut report = chat.cli(operation).await?;
        report.view.rows.append(&mut report.cli_notes);
        chat.verify().await?;
        if report.view.expired() {
            return Err(CHANGED.into());
        }
        printer.value(&report.view.text(), report.json)
    })
}

struct Report {
    view: View,
    json: Value,
    cli_notes: Vec<String>,
}

struct Chat {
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
}

impl Chat {
    fn label(&self, key: &str, english: &'static str) -> &'static str {
        harw_tui::i18n::tr_for(self.language, key, english)
    }

    fn issue<'a>(&self, error: &'a str) -> &'a str {
        match error {
            activity::REFERENCE => self.label(
                "personal.job_required",
                "Select a current, private owner-approved job reference first.",
            ),
            activity::LOST => self.label(
                "personal.job_lost",
                "Admission unconfirmed. Check the saved job status before any retry.",
            ),
            NOT_SELECTED => self.label("personal.not_selected", "Select a personal UIA first."),
            CHANGED => self.label(
                "personal.changed",
                "The reviewed view changed. Reopen the selection or history.",
            ),
            UNAVAILABLE => self.label(
                "personal.unavailable",
                "Access or connection to this UIA is unavailable.",
            ),
            UNCERTAIN => self.label(
                "personal.uncertain",
                "Delivery unconfirmed. Check the receipt and history. No automatic retry.",
            ),
            _ => error,
        }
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
        let (source, binding) =
            discovery::scoped_source(home, alias, "harw.cli.personal-chat.v1").await?;
        if source.enrollment.profile != profile {
            return Err(CHANGED.into());
        }
        let store = Store::open(&source.enrollment.profile_dir, binding)?;
        let client = discovery::client(&source).await?;
        Ok(Self {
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
    }

    async fn directory(&self) -> Result<Vec<Snapshot>, String> {
        self.verify().await?;
        discovery::snapshots(
            async || self.verify().await,
            async |request: harwness_sdk::DiscoveryRequest| {
                self.client
                    .discover(&request)
                    .await
                    .map_err(|_| UNAVAILABLE.to_owned())
            },
        )
        .await
    }

    async fn refresh(&mut self, choice: Option<(&str, &str)>) -> Result<Vec<Snapshot>, String> {
        let rows = self.directory().await?;
        self.store.edit(|state| state.reconcile(&rows))?;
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
            return Ok(rows);
        };
        self.verify().await?;
        let next = self
            .client
            .presentation(&picked.instance)
            .await
            .map_err(|_| UNAVAILABLE)?;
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
        let permissions = optional(self.client.permissions(&authority).await)?;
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
        let pending = self.store.state().current()?.pending.is_some();
        let view = View {
            title: format!("{} · {label}", selected.display_name),
            removal_review: Some(self.removal_review()?),
            valid_until: self.valid_until,
            subtitle: format!(
                "{id} · {} · {} · v{}{unread}",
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
        Ok(Report {
            view,
            cli_notes: Vec::new(),
            json: json!({
                "version": 1, "scope": "personal_remote", "host": self.source.alias,
                "instance_id": id, "display_name": selected.display_name,
                "availability": selected.availability, "config_revision": selected.config_revision,
                "coordinator_epoch": selected.instance.coordinator.epoch, "unread_count": selected.unread_count,
                "pending": pending, "data": data,
            }),
        })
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
            Operation::History { before, item, part } => {
                self.history(before.as_deref(), item.as_deref(), part).await
            }
            Operation::Send { review, export } => {
                let body = read_message()?;
                self.submit(&body, &review, export.as_deref()).await
            }
            Operation::Receipt => self.lookup().await,
            Operation::Acknowledge { review } => self.acknowledge(&review),
            Operation::Setup => self.setup().await,
            Operation::Notebook(arguments) => self.notebook_cli(arguments).await,
            Operation::Settings => self.settings(None).await,
            Operation::Apply { index, review } => self.settings(Some((index, &review))).await,
            Operation::Persona => self.persona().await,
            Operation::Lifecycle => self.lifecycle(None).await,
            Operation::Pause { review } => self.lifecycle(Some((true, &review))).await,
            Operation::Resume { review } => self.lifecycle(Some((false, &review))).await,
            Operation::Watch { kind, reference } => self.watch(kind, &reference).await,
            Operation::Activity => self.activity().await,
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
            Operation::Outreach(args) => {
                let (action, review) = args.command()?;
                self.outreach(action, review.as_deref()).await
            }
            Operation::Forget { .. } => self.forget(),
        }
    }

    fn removal_review(&self) -> Result<String, String> {
        let slot = self.store.state().current()?;
        digest(&(
            "harw.cli.personal.forget.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            &slot.pending,
            &slot.watch,
        ))
    }

    fn forget(&mut self) -> Result<Report, String> {
        self.selected()?;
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
        let mut terminal = tokio::task::spawn_blocking(move || {
            harw_tui::hosted::personal::run_with_documents(
                language,
                sender,
                replies,
                artifact::selected,
            )
        });
        let drive = async {
            let mut pending = commands.recv().await;
            while let Some(command) = pending {
                let mut result = self
                    .execute(command)
                    .await
                    .map_err(|error| self.issue(&error).to_owned());
                if result.is_err() {
                    self.retire();
                }
                let live = result
                    .as_mut()
                    .ok()
                    .and_then(|view| self.activity_stream(view));
                if views.send(result).await.is_err() {
                    break;
                }
                pending = self.next_command(&mut commands, live).await;
            }
        };
        tokio::select! {
            result = &mut terminal => result,
            () = drive => terminal.await,
        }
        .map_err(|_| "Terminalansicht ist beendet.".to_owned())?
    }

    async fn execute(&mut self, command: Command) -> Result<View, String> {
        if matches!(command, Command::Directory) {
            self.retire();
            let rows = self.directory().await?;
            self.store.edit(|state| state.reconcile(&rows))?;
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
        let result = match command {
            Command::Open | Command::Directory | Command::Select { .. } | Command::Latest => {
                if self.require(Capability::ReadConversation).is_ok() {
                    self.history(None, None, None).await?
                } else {
                    self.access_menu()?
                }
            }
            Command::Inbox => self.inbox(None).await?,
            Command::MarkRead { review } => self.inbox(Some(&review)).await?,
            Command::Older => self.older().await?,
            Command::Continue(index) => self.more(index).await?,
            Command::Submit { text, review } => self.submit(&text, &review, None).await?,
            Command::Setup => self.setup().await?,
            Command::Notebook(request) => self.notebook(request).await?,
            Command::SuggestNote {
                item,
                review,
                confirm,
            } => self.suggest_note(item, review, confirm).await?,
            Command::EditNote(_) => return Err(CHANGED.into()),
            Command::Settings => self.settings(None).await?,
            Command::Apply { index, review } => self.settings(Some((index, &review))).await?,
            Command::Capabilities => self.access_menu()?,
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
            Command::Outreach { action, review } => {
                self.outreach(action, review.as_deref()).await?
            }
            Command::Persona => self.persona().await?,
            Command::Lifecycle => self.lifecycle(None).await?,
            Command::Transition { pause, review } => self.lifecycle(Some((pause, &review))).await?,
            Command::Receipt => self.lookup().await?,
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
        };
        self.verify().await?;
        Ok(result.view)
    }
}

// Do not compare clocks on different devices. Charge the whole round trip
// against the coordinator-reported lifetime and cap a display at one day.
fn projection_deadline(
    start: Instant,
    checked: jiff::Timestamp,
    expiry: jiff::Timestamp,
) -> Result<Instant, String> {
    let nanos = (expiry.as_nanosecond() - checked.as_nanosecond()).min(86_400_000_000_000);
    let elapsed = Duration::from_nanos(u64::try_from(nanos).map_err(|_| CHANGED)?);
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
mod tests;
