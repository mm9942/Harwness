//! Plan R9, Teil F: Job-Verwaltung der harw-Sitzung und Zustellung ihrer
//! Ereignisse an die Agenten (`harw-tool-job`).
//!
//! # Verantwortungsbereich
//! - [`SessionJobs`]: genau eine [`JobManager`] je Montage (Wurzel und alle
//!   Kinder teilen sie), Logs unter `<projekt>/.harw/state/jobs/<job_id>/`.
//! - [`JobEventRouter`]: Zustellung jedes [`JobNotification`] als
//!   Systemnotiz an die **erste noch lebende** Sitzung entlang
//!   [`harw_tool_job::JobOwner::delivery_chain`] — ein laufendes Kind über
//!   sein Postfach ([`ChildComms::deliver_result_to_running_child`], gelesen an
//!   seiner nächsten Runden-Grenze), die Wurzel über die Notizen-Warteschlange,
//!   die die TUI abholt ([`JobEventRouter::take_root_notes`]). Endet die Kette
//!   ohne lebenden Empfänger, landet die Notiz bei der Wurzel (UIA). Jedes
//!   Ereignis erscheint zusätzlich in [`JobEventRouter::take_ui_events`] und
//!   als Invalidierungssignal `Knowledge { area: "jobs" }` auf dem
//!   Agenten-Bus (Jobs-Gruppe des Agenten-Panels).
//! - [`JobEventRouter::lineage`]: die Elternkette einer Sitzung über die
//!   Journale des Spawners (Besitz: Erzeuger plus Vorfahren).
//!
//! # Ende eines Jobs als Benachrichtigung (R18 F8)
//! Das Ende eines Jobs ([`JobEvent::Finished`]) ist die Benachrichtigung,
//! auf die ein Agent reagiert. There is no blocking wait tool: delegated work
//! runs only in the background.
//! Ein laufendes Kind liest die Notiz an seiner nächsten Runden-Grenze aus
//! dem Postfach; an der Wurzel markiert [`JobNotification::event`]
//! `is_finished()` die Notiz, und die TUI startet damit im Leerlauf einen
//! Auto-Turn der UIA (`harw-tui` `app/jobs_glue.rs`).
//!
//! # Nebenläufigkeit
//! Der [`harw_tool_job::JobNotifier`] der Verwaltung ist ein
//! [`ChannelNotifier`] (blockiert nie); ein Tokio-Task
//! ([`spawn_forwarder`]) liest den Kanal und ruft [`JobEventRouter::route`].
//! Spawner-Kommunikation und Wurzel-Id werden nach dem Bau des Spawners über
//! [`JobEventRouter::bind`] nachgetragen; bis dahin gepufferte Ereignisse
//! bleiben im Kanal. Alle Sperren sind Blätter und werden nie über ein
//! `await` gehalten.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use harw_core::{AgentEventHub, ChildComms};
use harw_tool_job::{
    ChannelNotifier, FnLineage, JobEvent, JobLineage, JobManager, JobManagerConfig, JobNotification,
};
use harw_types::{
    ContentDigest, ItemId, SessionId,
    background_result::{BackgroundResult, BackgroundSource},
};
use tokio::sync::{Notify, mpsc};

/// Höchstzahl gepufferter Notizen an die Wurzel bzw. Oberflächen-Ereignisse
/// (älteste fallen zuerst heraus).
pub const JOB_EVENT_BUFFER: usize = 256;

/// Höchstzahl Schritte beim Ablaufen der Elternkette (Schutz gegen Zyklen).
const MAX_LINEAGE_HOPS: usize = 64;

/// Bereich des Invalidierungssignals auf dem Agenten-Bus.
pub const JOBS_EVENT_AREA: &str = "jobs";

/// Limits for the records of finished jobs, from `[retention.job_logs]`.
/// `None` if that class is switched off; nothing is removed then.
#[must_use]
pub fn job_record_retention(
    retention: &harw_config::RetentionSection,
) -> Option<harw_tool_job::manager::JobRecordRetention> {
    retention
        .job_records()
        .map(|class| harw_tool_job::manager::JobRecordRetention {
            max_age: class.max_age_secs.map(std::time::Duration::from_secs),
            max_bytes: class.max_bytes,
            max_records: class.max_files,
            keep_newest: class.keep_newest,
        })
}

/// Like [`job_record_retention`], from the configuration of `home`. If it
/// cannot be read this is `None`, so nothing is removed.
#[must_use]
pub fn home_job_record_retention(
    home: &Path,
) -> Option<harw_tool_job::manager::JobRecordRetention> {
    let layers = harw_home::paths::config_layers(home).ok()?;
    let config = harw_config::discover_config(&layers).ok()?;
    job_record_retention(&config.harness.retention)
}

/// Wohin ein Job-Ereignis zugestellt wurde.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobDelivery {
    /// In das Postfach dieses laufenden Kindes.
    Child(String),
    /// An die Wurzel (UIA): Besitzer, Vorfahr oder letzter Ausweg.
    Root,
}

// The root and its journal collection are one authority boundary. Two
// independent OnceLocks permitted binding a different spawner after bind(None).
#[derive(Debug)]
struct JobRouterBinding {
    root: SessionId,
    comms: Option<Arc<ChildComms>>,
}

/// Zustellung von Job-Ereignissen (siehe Moduldoku).
#[derive(Debug, Default)]
pub struct JobEventRouter {
    binding: OnceLock<JobRouterBinding>,
    agent_events: OnceLock<AgentEventHub>,
    root_notes: Mutex<VecDeque<JobNotification>>,
    ui_events: Mutex<VecDeque<JobNotification>>,
    wake: Notify,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl JobEventRouter {
    /// Ein ungebundener Router (Wurzel und Spawner kommen über
    /// [`Self::bind`]).
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Trägt die Kommunikation des Spawners (optional: ohne Spawner gibt es
    /// keine Kinder) und die Wurzel-Sitzung nach. Ein zweiter Aufruf ändert
    /// nichts.
    pub fn bind(&self, comms: Option<Arc<ChildComms>>, root: SessionId) {
        let _ = self.binding.set(JobRouterBinding { root, comms });
    }

    /// Hängt den Agenten-Bus an (Invalidierungssignal für die Oberfläche).
    pub fn attach_agent_events(&self, hub: AgentEventHub) {
        let _ = self.agent_events.set(hub);
    }

    /// Die Wurzel-Sitzung, sobald gebunden.
    #[must_use]
    pub fn root(&self) -> Option<&SessionId> {
        self.binding.get().map(|binding| &binding.root)
    }

    /// Only a complete chain of journal edges confers ancestor control over
    /// a new job. Notification fallback to the UI never grants stop authority.
    #[must_use]
    pub fn ancestors(&self, session: &SessionId) -> Vec<String> {
        let Some(JobRouterBinding { root, comms: Some(comms) }) = self.binding.get() else {
            return Vec::new();
        };
        comms.verified_job_ancestors(session, root, MAX_LINEAGE_HOPS)
    }

    /// Die Elternkette als [`JobLineage`] für `job_tools`.
    #[must_use]
    pub fn lineage(self: &Arc<Self>) -> Arc<dyn JobLineage> {
        let router = Arc::clone(self);
        Arc::new(FnLineage(move |session: &SessionId| {
            router.ancestors(session)
        }))
    }

    /// Stellt eine Meldung zu (siehe Moduldoku) und meldet sie der
    /// Oberfläche.
    ///
    /// # Returns
    /// Den tatsächlichen Empfänger.
    pub fn route(&self, notification: JobNotification) -> JobDelivery {
        let root = self.root();
        let mut delivery = JobDelivery::Root;
        for session in notification.owner.delivery_chain() {
            if root.is_some_and(|root| root.as_str() == session) {
                break;
            }
            let Some(comms) = self.binding.get().and_then(|binding| binding.comms.as_ref()) else {
                continue;
            };
            let Ok(id) = SessionId::try_from_str(session) else {
                continue;
            };
            if job_background_result(&notification, &id)
                .is_some_and(|record| comms.deliver_result_to_running_child(record))
            {
                delivery = JobDelivery::Child(session.to_owned());
                break;
            }
        }
        tracing::info!(
            job_id = %notification.event.job_id(),
            owner = %notification.owner.session,
            delivered_to = ?delivery,
            finished = notification.event.is_finished(),
            "runtime.jobs.event_routed"
        );
        if delivery == JobDelivery::Root {
            push_root_note(&mut lock(&self.root_notes), notification.clone());
        }
        {
            let mut ui = lock(&self.ui_events);
            if ui.len() >= JOB_EVENT_BUFFER {
                ui.pop_front();
            }
            ui.push_back(notification.clone());
        }
        if let Some(hub) = self.agent_events.get() {
            let agent = root.cloned().unwrap_or_else(SessionId::new);
            hub.publish_knowledge(
                agent,
                JOBS_EVENT_AREA,
                Some(notification.event.job_id().to_string()),
            );
        }
        // `notify_one` hinterlegt eine Erlaubnis, falls die Oberfläche gerade
        // nicht wartet — kein Ereignis geht zwischen Abholen und Warten
        // verloren.
        self.wake.notify_one();
        delivery
    }

    /// Entnimmt die Notizen an die Wurzel (älteste zuerst). Fortschritt
    /// desselben Jobs ist zusammengefasst: nur die jüngste
    /// Fortschrittsnotiz bleibt stehen.
    #[must_use]
    pub fn take_root_notes(&self) -> Vec<JobNotification> {
        lock(&self.root_notes).drain(..).collect()
    }

    /// Entnimmt alle Ereignisse für die Oberfläche (älteste zuerst).
    #[must_use]
    pub fn take_ui_events(&self) -> Vec<JobNotification> {
        lock(&self.ui_events).drain(..).collect()
    }

    /// Wartet auf das nächste zugestellte Ereignis.
    pub async fn notified(&self) {
        self.wake.notified().await;
    }
}

/// Snapshot a job notification for an authorized recipient with a stable ID.
pub fn job_background_result(
    notification: &JobNotification,
    recipient: &SessionId,
) -> Option<BackgroundResult> {
    if !notification.owner.may_control(recipient.as_str()) {
        return None;
    }
    let delivery = serde_json::to_vec(&(
        "harw/job-background-delivery/v1",
        recipient,
        &notification.owner,
        &notification.event,
    ))
    .ok()?;
    let id = ItemId::try_from_str(format!("job-result-{}", ContentDigest::of(&delivery))).ok()?;
    BackgroundResult::capture_with_id(
        id,
        recipient.clone(),
        BackgroundSource::Job {
            owner: SessionId::try_from_str(&notification.owner.session).ok()?,
            job_id: notification.event.job_id().as_str().to_owned(),
        },
        notification.event.render_note(),
    )
}

/// Reiht eine Wurzel-Notiz ein; eine noch nicht abgeholte
/// Fortschrittsnotiz desselben Jobs wird ersetzt.
fn push_root_note(queue: &mut VecDeque<JobNotification>, notification: JobNotification) {
    if matches!(notification.event, JobEvent::Progress { .. }) {
        let job_id = notification.event.job_id().clone();
        queue.retain(|queued| {
            !(matches!(queued.event, JobEvent::Progress { .. }) && *queued.event.job_id() == job_id)
        });
    }
    if queue.len() >= JOB_EVENT_BUFFER {
        queue.pop_front();
    }
    queue.push_back(notification);
}

/// Die Job-Verwaltung einer Montage samt Zustellung.
#[derive(Debug, Clone)]
pub struct SessionJobs {
    /// Die Job-Verwaltung (Wurzel und Kinder teilen sie).
    pub manager: Arc<JobManager>,
    /// Die Zustellung ihrer Ereignisse.
    pub router: Arc<JobEventRouter>,
}

impl SessionJobs {
    /// Legt `<state_dir>/jobs` an, lädt frühere Jobs und verbindet die
    /// Verwaltung über einen [`ChannelNotifier`] mit einem neuen Router.
    ///
    /// # Returns
    /// Die Verwaltung und die Empfangsseite ihrer Meldungen; der Aufrufer
    /// startet [`spawn_forwarder`], sobald eine Tokio-Laufzeit läuft.
    ///
    /// `max_running` ist `[jobs] max_running` (siehe
    /// `harw_config::harness_config::JobsToml::effective_max_running`) und
    /// wird zu `JobManagerConfig::max_running_jobs`. `home` ist das
    /// harw-Home; darunter liegen die Belege des Befehls-Ports
    /// ([`command_jobs_dir`]), nicht unter `state_dir`.
    ///
    /// # Errors
    /// Wenn das Job-Verzeichnis nicht angelegt werden kann.
    pub fn open(
        home: &Path,
        state_dir: &Path,
        max_running: u32,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<JobNotification>)> {
        Self::open_with_port(
            home,
            state_dir,
            max_running,
            &harw_command::HostPortOptions::default(),
        )
    }

    /// Wie [`SessionJobs::open`], installiert den Befehls-Port aber mit
    /// `port` (PL-97 E3: `[jobs] cgroup_root` und `[jobs] trampoline` aus
    /// vertrauenswürdigen Schichten, siehe [`host_port_options`]). Der Port
    /// führt seine Belege unter [`command_jobs_dir`] von `home`; ein schon
    /// installierter Port bleibt.
    ///
    /// # Errors
    /// Wie [`SessionJobs::open`].
    pub fn open_with_port(
        home: &Path,
        state_dir: &Path,
        max_running: u32,
        port: &harw_command::HostPortOptions,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<JobNotification>)> {
        let (notifier, receiver) = ChannelNotifier::channel();
        let mut config = JobManagerConfig::new(state_dir);
        // `[jobs] max_running` (1–256, beim Parsen geprüft); defensiv geklemmt.
        config.max_running_jobs = usize::try_from(max_running.clamp(1, 256)).unwrap_or(16);
        let manager = JobManager::new(config, Arc::new(notifier))?;
        // Jobs start only through the job runtime (PL-93).
        harw_command::install_host(&command_jobs_dir(home), port);
        Ok((
            Self {
                manager,
                router: JobEventRouter::new(),
            },
            receiver,
        ))
    }

    /// Die Verdrahtung für die Registry-Montage (`job.*`).
    #[must_use]
    pub fn wiring(&self) -> harw_registry_defaults::JobWiring {
        harw_registry_defaults::JobWiring::new(Arc::clone(&self.manager), self.router.lineage())
    }
}

/// Der eine Ort der Job-Belege des Befehls-Ports: für jeden Einstieg, der
/// ihn installiert, und für den Eindämmungsbeleg, der sie liest. Er hängt am
/// Home und nicht am Projekt, weil der Leser nur das Home kennt.
#[must_use]
pub fn command_jobs_dir(home: &Path) -> PathBuf {
    harw_home::paths::cache_dir(home).join("command-jobs")
}

/// Die vertrauenswürdigen Eingaben des Befehls-Ports aus `[jobs]` (PL-97
/// E3): `cgroup_root` und `trampoline`. Eine nicht vertrauenswürdige
/// Projektschicht kann beide nicht setzen (`harw_config` verwirft sie).
#[must_use]
pub fn host_port_options(
    jobs: &harw_config::harness_config::JobsToml,
) -> harw_command::HostPortOptions {
    harw_command::HostPortOptions {
        cgroup_root: jobs.cgroup_root.clone(),
        trampoline: jobs.trampoline.clone(),
    }
}

/// Startet den Weiterleitungs-Task (Kanal → [`JobEventRouter::route`]).
///
/// # Returns
/// `false` ohne laufende Tokio-Laufzeit (dann bleibt der Kanal ungelesen;
/// Job-Werkzeuge funktionieren weiter, nur ohne Notizen).
pub fn spawn_forwarder(
    router: Arc<JobEventRouter>,
    mut receiver: mpsc::UnboundedReceiver<JobNotification>,
) -> bool {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                while let Some(notification) = receiver.recv().await {
                    router.route(notification);
                }
                tracing::debug!("runtime.jobs.forwarder_closed");
            });
            true
        }
        Err(error) => {
            tracing::debug!(error = %error, "runtime.jobs.no_tokio_runtime_skipping_forwarder");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult};
    use harw_tool_job::{JobId, JobOwner, JobState};

    fn job_id(raw: &str) -> TestResult<JobId> {
        JobId::parse(raw).ok_or(TestError::Missing("gültige Job-Id"))
    }

    fn finished(job: &str) -> TestResult<JobEvent> {
        Ok(JobEvent::Finished {
            job_id: job_id(job)?,
            name: "build".to_owned(),
            state: JobState::Succeeded,
            exit_code: Some(0),
            signal: None,
            duration_secs: 3,
            tail: vec!["done".to_owned()],
        })
    }

    fn progress(job: &str, lines: u64) -> TestResult<JobEvent> {
        Ok(JobEvent::Progress {
            job_id: job_id(job)?,
            name: "build".to_owned(),
            elapsed_secs: 60,
            progress: None,
            lines,
            warnings: 0,
            errors: 0,
            last_line: None,
        })
    }

    /// Plan R9, Teil F: die Notiz eines beendeten Jobs erreicht das
    /// besitzende Kind; nach dessen Ende den Elternteil; nach dessen Ende
    /// die Wurzel — und jedes Ereignis erscheint für die Oberfläche und auf
    /// dem Agenten-Bus.
    #[test]
    fn finished_job_note_reaches_owner_then_parent_then_root_and_the_ui() -> TestResult {
        let comms = Arc::new(ChildComms::default());
        let root = SessionId::new();
        let orchestrator = SessionId::new();
        let worker = SessionId::new();
        comms.open_journal(&orchestrator, &root, "coding-orchestrator", None);
        comms.open_journal(&worker, &orchestrator, "executor", None);
        let hub = AgentEventHub::default();
        let mut bus = hub.subscribe();
        let router = JobEventRouter::new();
        router.bind(Some(Arc::clone(&comms)), root.clone());
        router.attach_agent_events(hub);

        // Besitz: Erzeuger plus Vorfahren bis zur Wurzel.
        let ancestors = router.ancestors(&worker);
        assert_eq!(
            ancestors,
            vec![orchestrator.as_str().to_owned(), root.as_str().to_owned()]
        );
        assert!(router.ancestors(&root).is_empty());
        let owner = JobOwner::new(worker.as_str(), ancestors);

        let event = finished("job-1")?;
        let note = event.render_note();
        let notification = JobNotification {
            owner: owner.clone(),
            event,
        };

        // 1. Der Worker läuft: sein Postfach.
        assert_eq!(
            router.route(notification.clone()),
            JobDelivery::Child(worker.as_str().to_owned())
        );
        let records = comms.pending_results(&worker);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].body(), note);
        assert!(records[0].valid_for(&worker));

        // 2. Der Worker ist beendet: der Orchestrator.
        comms.close_journal(&worker);
        assert_eq!(
            router.route(notification.clone()),
            JobDelivery::Child(orchestrator.as_str().to_owned())
        );
        let records = comms.pending_results(&orchestrator);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].body(), note);
        assert!(records[0].valid_for(&orchestrator));
        assert!(router.take_root_notes().is_empty());

        // 3. Beide beendet: die Wurzel (UIA/TUI).
        comms.close_journal(&orchestrator);
        assert_eq!(router.route(notification), JobDelivery::Root);
        let root_notes = router.take_root_notes();
        assert_eq!(root_notes.len(), 1);
        assert_eq!(root_notes[0].event.render_note(), note);

        // Die Oberfläche sieht jedes der drei Ereignisse …
        assert_eq!(router.take_ui_events().len(), 3);
        // … und der Agenten-Bus trägt das Invalidierungssignal.
        let mut signals = 0;
        while let Ok(event) = bus.try_recv() {
            if let harw_core::AgentEventKind::Knowledge { area, id } = event.kind {
                assert_eq!(area, JOBS_EVENT_AREA);
                assert_eq!(id.as_deref(), Some("job-1"));
                signals += 1;
            }
        }
        assert_eq!(signals, 3);
        Ok(())
    }

    /// R18 F8 (EX-06): das Ende eines Jobs der Wurzel wird als Notiz
    /// zugestellt, die ein Ende trägt (Auslöser des Auto-Turns der TUI) und
    /// Zustand und Exit-Code nennt; ein laufender Besitzer bekommt sie in
    /// sein Postfach — nobody has to block waiting for it.
    #[test]
    fn job_completion_is_delivered_as_a_notification() -> TestResult {
        let comms = Arc::new(ChildComms::default());
        let root = SessionId::new();
        let worker = SessionId::new();
        comms.open_journal(&worker, &root, "executor", None);
        let router = JobEventRouter::new();
        router.bind(Some(Arc::clone(&comms)), root.clone());

        // Job der Wurzel (UIA): Notiz an die Wurzel, als Ende markiert.
        let own = JobNotification {
            owner: JobOwner::new(root.as_str(), Vec::new()),
            event: finished("job-root")?,
        };
        assert_eq!(router.route(own), JobDelivery::Root);
        let notes = router.take_root_notes();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].event.is_finished());
        let text = notes[0].event.render_note();
        assert!(text.contains("job-root"), "{text}");
        assert!(text.contains("finished"), "{text}");
        assert!(text.contains("exit code 0"), "{text}");

        // Job eines laufenden Kindes: Notiz in dessen Postfach.
        let child = JobNotification {
            owner: JobOwner::new(worker.as_str(), vec![root.as_str().to_owned()]),
            event: finished("job-child")?,
        };
        let expected =
            job_background_result(&child, &worker).ok_or(TestError::Missing("job result"))?;
        assert_eq!(
            job_background_result(&child, &worker),
            Some(expected.clone())
        );
        assert_ne!(
            job_background_result(&child, &root).map(|result| result.id().clone()),
            Some(expected.id().clone()),
        );
        assert!(job_background_result(&child, &SessionId::new()).is_none());
        assert_eq!(
            router.route(child),
            JobDelivery::Child(worker.as_str().to_owned())
        );
        let inbound = comms.pending_results(&worker);
        assert_eq!(inbound.len(), 1);
        assert_eq!(inbound[0], expected);
        assert!(inbound[0].body().contains("job-child"));
        assert!(router.take_root_notes().is_empty());
        Ok(())
    }

    /// Fortschritt an die Wurzel wird je Job zusammengefasst.
    #[test]
    fn root_progress_notes_are_coalesced_per_job() -> TestResult {
        let router = JobEventRouter::new();
        let root = SessionId::new();
        router.bind(None, root.clone());
        let owner = JobOwner::new(root.as_str(), Vec::new());
        for (job, lines) in [("job-a", 1), ("job-b", 1), ("job-a", 2)] {
            let event = progress(job, lines)?;
            assert_eq!(
                router.route(JobNotification {
                    owner: owner.clone(),
                    event,
                }),
                JobDelivery::Root
            );
        }
        let notes = router.take_root_notes();
        assert_eq!(notes.len(), 2);
        assert!(matches!(
            notes[1].event,
            JobEvent::Progress { lines: 2, .. }
        ));
        Ok(())
    }

    #[test]
    fn job_control_requires_an_unbroken_chain_to_the_bound_root() {
        let root = SessionId::new();
        let worker = SessionId::new();
        let mid = SessionId::new();
        let foreign = SessionId::new();
        let comms = Arc::new(ChildComms::default());
        let router = JobEventRouter::new();
        let lineage = router.lineage();
        let owner = || JobOwner::new(worker.as_str(), lineage.ancestors(&worker));
        assert!(owner().ancestors.is_empty());
        router.bind(Some(Arc::clone(&comms)), root.clone());
        assert!(!owner().may_control(root.as_str()));
        comms.open_journal(&worker, &mid, "worker", None);
        assert!(!owner().may_control(mid.as_str()));
        comms.open_journal(&mid, &worker, "loop", None);
        assert!(owner().ancestors.is_empty());
        comms.open_journal(&mid, &foreign, "detached", None);
        assert!(owner().ancestors.is_empty());
        comms.open_journal(&mid, &root, "assigned", None);
        let assigned = owner();
        assert!(assigned.may_control(worker.as_str()));
        assert!(assigned.may_control(mid.as_str()));
        assert!(assigned.may_control(root.as_str()));
        assert!(!assigned.may_control(foreign.as_str()));
        assert!(comms.verified_job_ancestors(&worker, &root, 1).is_empty());
        comms.close_journal(&mid);
        assert!(owner().ancestors.is_empty());
    }

    #[test]
    fn late_spawner_cannot_supply_control_to_an_unrelated_root() {
        let router = JobEventRouter::new();
        let root = SessionId::new();
        let worker = SessionId::new();
        router.bind(None, root.clone());
        let foreign = Arc::new(ChildComms::default());
        foreign.open_journal(&worker, &root, "worker", None);
        router.bind(Some(foreign), SessionId::new());
        assert_eq!(router.root(), Some(&root));
        assert!(router.ancestors(&worker).is_empty());
    }

    /// Ohne gebundenen Spawner endet die Kette bei der Wurzel.
    #[test]
    fn unbound_router_delivers_to_the_root() -> TestResult {
        let router = JobEventRouter::new();
        let event = finished("job-x")?;
        let owner = JobOwner::new(SessionId::new().as_str(), Vec::new());
        assert_eq!(
            router.route(JobNotification { owner, event }),
            JobDelivery::Root
        );
        assert_eq!(router.take_root_notes().len(), 1);
        Ok(())
    }

    /// `[jobs] max_running` landet unverändert in
    /// `JobManagerConfig::max_running_jobs`.
    #[test]
    fn session_jobs_open_applies_configured_max_running() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (jobs, _rx) = SessionJobs::open(dir.path(), dir.path(), 3)?;
        assert_eq!(jobs.manager.config().max_running_jobs, 3);
        Ok(())
    }

    /// Der Ort bleibt fest: laufende Jobs haben dort schon Belege.
    #[test]
    fn command_jobs_live_below_the_home_cache() {
        assert_eq!(
            command_jobs_dir(Path::new("/h")),
            Path::new("/h/cache/command-jobs")
        );
    }

    /// PL-97 E3: `[jobs] cgroup_root` und `[jobs] trampoline` erreichen den
    /// Befehls-Port unverändert.
    #[test]
    fn host_port_options_carry_the_jobs_cgroup_root_and_trampoline() {
        let jobs = harw_config::harness_config::JobsToml {
            cgroup_root: Some("/sys/fs/cgroup/harw.slice".into()),
            trampoline: Some("/opt/harw/bin/harw-job-exec".into()),
            ..Default::default()
        };
        let options = host_port_options(&jobs);
        assert_eq!(options.cgroup_root, jobs.cgroup_root);
        assert_eq!(options.trampoline, jobs.trampoline);
        assert_eq!(
            host_port_options(&harw_config::harness_config::JobsToml::default()),
            harw_command::HostPortOptions::default()
        );
    }

    /// Werte außerhalb von 1..=256 werden defensiv geklemmt (die eigentliche
    /// Prüfung liegt beim Parsen von `[jobs] max_running`).
    #[test]
    fn session_jobs_open_clamps_out_of_range_max_running() -> TestResult {
        let dir_low = tempfile::tempdir()?;
        let (jobs_low, _rx_low) = SessionJobs::open(dir_low.path(), dir_low.path(), 0)?;
        assert_eq!(jobs_low.manager.config().max_running_jobs, 1);

        let dir_high = tempfile::tempdir()?;
        let (jobs_high, _rx_high) = SessionJobs::open(dir_high.path(), dir_high.path(), 1000)?;
        assert_eq!(jobs_high.manager.config().max_running_jobs, 256);
        Ok(())
    }
}
