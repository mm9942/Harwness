//! `harw uia policy`: the owner's local view and changes of the policy. A
//! change is previewed first and then confirmed with its exact token.

use std::{
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantNoticeKind, AssistantPolicySettings, AssistantResearchMode,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaPolicy, PersonalUiaRecord},
};
use harw_types::{ContentDigest, DeviceId, PermissionTier, SessionId};
use jiff::{Timestamp, tz::TimeZone};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    access::{self, Access},
    change, project_id, remote, unavailable,
};
use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_budget::micro_usd,
    personal_uia_cycle::{require_local_writer, resolve_workspace},
    personal_uia_grant::{Target, active_device},
    personal_uia_provision::INVALID_CONFIRMATION,
};

const UNREADABLE: &str = "Die gespeicherte Richtlinie ist nicht lesbar. Hintergrundarbeit steht still. Setze sie mit „policy set --reset-unreadable“ zurück.";
const UNCHANGED: &str = "Diese Angaben ändern nichts an der Richtlinie.";
const INVALID: &str = "Ungültige Richtlinie. Prüfe Namen, Listen und Fristen (1 bis 3650 Tage).";
const NO_MEMORY_RETENTION: &str =
    "Das Löschen von Erinnerungen nach Alter ist noch nicht verfügbar. Es wurde nichts geändert.";

#[derive(Debug, Args)]
pub struct PolicyArgs {
    /// Eigenes Owner-Gerät mit aktueller Mitgliedschaft an diesem Gateway.
    #[arg(long)]
    device: String,
    /// Persönliche UIA, für die die Richtlinie gilt. Nötig bei mehreren Instanzen.
    #[arg(long)]
    instance: Option<String>,
    #[command(subcommand)]
    operation: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Zeigt Richtlinie, Pausen, Grenzen und den heutigen Verbrauch.
    Show,
    /// Ändert nur die genannten Felder, nach Vorschau und Bestätigung.
    Set(Box<SetArgs>),
    /// Hält jede Hintergrundarbeit an. Nichts geht verloren, Gespräche laufen weiter.
    Pause {
        /// Führt die Pause aus. Ohne diese Angabe erscheint nur eine Vorschau.
        #[arg(long)]
        confirm: bool,
    },
    /// Setzt angehaltene Hintergrundarbeit nach Vorschau und Bestätigung fort.
    Resume {
        /// Exakte Bestätigung der Vorschau.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Gibt die Richtlinie für das gewählte Gerät frei oder entzieht die Freigabe.
    /// Sie endet mit der Gerätefreigabe, bei einer unbefristeten erst mit dem Widerruf.
    Share {
        /// read zeigt, restrict darf auch pausieren und einschränken, manage nach
        /// Bestätigung am Gerät auch lockern und fortsetzen, off entzieht alles.
        #[arg(long, value_enum)]
        access: ShareAccess,
        /// Exakte Bestätigung der Vorschau.
        #[arg(long)]
        confirm: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ShareAccess {
    Read,
    Restrict,
    Manage,
    Off,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Background {
    Off,
    Observe,
    ApprovedWork,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Research {
    SuggestOnly,
    Authorized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Switch {
    On,
    Off,
}

/// A number, or `none` for no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limit(Option<u64>);

/// A kind of notice, or `none` for an empty list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Quiet(Option<AssistantNoticeKind>);

#[derive(Debug, Default, Args)]
struct SetArgs {
    /// Hintergrundarbeit: aus, nur Prüfungen und Gesprächsanstöße, oder auch
    /// freigegebene Aufträge.
    #[arg(long, value_enum)]
    background: Option<Background>,
    /// Ob Nachrichten im Gespräch neue Vorlieben speichern dürfen.
    #[arg(long, value_enum)]
    memory_capture: Option<Switch>,
    /// Ob wiederkehrende Recherchen laufen dürfen. Eine einzeln verlangte Recherche
    /// bleibt immer möglich.
    #[arg(long, value_enum)]
    research: Option<Research>,

    /// Erlaubtes Thema für Recherchen und Gesprächsanstöße. Mehrfach möglich,
    /// ersetzt die Liste. Aufträge tragen kein Thema und werden davon nicht begrenzt.
    #[arg(long, value_name = "THEMA", conflicts_with_all = ["any_topic", "no_topic"])]
    topic: Vec<String>,
    /// Hebt die Einschränkung auf Themen auf.
    #[arg(long, conflicts_with = "no_topic")]
    any_topic: bool,
    /// Erlaubt kein Thema.
    #[arg(long)]
    no_topic: bool,

    /// Erlaubter Rechnername für Recherchen, etwa docs.example.org. Mehrfach
    /// möglich, ersetzt die Liste.
    #[arg(long, value_name = "HOST", conflicts_with_all = ["any_source", "no_source"])]
    source: Vec<String>,
    /// Hebt die Einschränkung auf Quellen auf.
    #[arg(long, conflicts_with = "no_source")]
    any_source: bool,
    /// Erlaubt keine Quelle.
    #[arg(long)]
    no_source: bool,

    /// Pfad eines vertrauten Projekts, in dem Aufträge laufen dürfen. Mehrfach
    /// möglich, ersetzt die Liste.
    #[arg(long, value_name = "PFAD", conflicts_with_all = ["any_project", "no_project"])]
    project: Vec<PathBuf>,
    /// Hebt die Einschränkung auf Projekte auf.
    #[arg(long, conflicts_with = "no_project")]
    any_project: bool,
    /// Erlaubt Aufträge in keinem Projekt.
    #[arg(long)]
    no_project: bool,

    /// Sitzung, aus der Aufträge starten dürfen. Mehrfach möglich, ersetzt die Liste.
    #[arg(long, value_name = "ID", conflicts_with_all = ["any_session", "no_session"])]
    session: Vec<String>,
    /// Hebt die Einschränkung auf Sitzungen auf.
    #[arg(long, conflicts_with = "no_session")]
    any_session: bool,
    /// Erlaubt Aufträge aus keiner Sitzung.
    #[arg(long)]
    no_session: bool,

    /// Höchstzahl der Modellaufrufe pro Tag im Hintergrund, none hebt sie auf.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    model_calls: Option<Limit>,
    /// Höchstzahl der Tokens pro Tag im Hintergrund, none hebt sie auf.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    tokens: Option<Limit>,
    /// Höchste Kosten pro Tag in US-Dollar. Ohne Preis im gemeinsamen Budget
    /// startet mit dieser Grenze keine Arbeit mit einem Modell.
    #[arg(long, value_name = "USD|none", value_parser = dollars)]
    cost_usd: Option<Limit>,
    /// Höchste Laufzeit pro Tag in Sekunden.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    wall_secs: Option<Limit>,
    /// Höchstzahl der Webabrufe pro Tag. Eine feste Obergrenze gilt weiterhin.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    web_requests: Option<Limit>,
    /// Höchstzahl der Hintergrundstarts pro Tag.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    wakes: Option<Limit>,
    /// Höchstzahl gleichzeitig laufender Hintergrundarbeiten.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    concurrent: Option<Limit>,

    /// Löscht beendete Recherchen nach so vielen Tagen. Belege einer noch aktiven
    /// Recherche bleiben bis zu deren Ende.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    research_days: Option<Limit>,
    /// Löscht Hinweise nach so vielen Tagen. Ungelesene Sicherheits- und
    /// Freigabehinweise bleiben.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    notice_days: Option<Limit>,
    /// Löscht Erinnerungen nach so vielen Tagen. Noch nicht verfügbar.
    #[arg(long, value_name = "N|none", value_parser = limit)]
    memory_days: Option<Limit>,
    /// Hinweisart, die nur still im Posteingang liegt, etwa research. Mehrfach
    /// möglich, ersetzt die Liste, none leert sie.
    #[arg(long, value_name = "ART|none", value_parser = quiet)]
    quiet: Vec<Quiet>,
    /// IANA-Zeitzone für den Tageswechsel, none überlässt sie dem System. Gibt es
    /// ein gemeinsames Budget, gilt dessen Zone.
    #[arg(long, value_name = "ZONE|none")]
    zone: Option<String>,

    /// Ersetzt eine nicht lesbare Richtlinie durch die Voreinstellung. Sie bleibt
    /// danach pausiert, bis du sie fortsetzt.
    #[arg(long)]
    reset_unreadable: bool,
    /// Exakte Bestätigung der Vorschau für diese Angaben.
    #[arg(long)]
    confirm: Option<String>,
}

fn limit(value: &str) -> Result<Limit, String> {
    if value == "none" {
        return Ok(Limit(None));
    }
    value
        .parse()
        .map(|value| Limit(Some(value)))
        .map_err(|_| "Gib eine ganze Zahl oder none an.".into())
}

fn dollars(value: &str) -> Result<Limit, String> {
    if value == "none" {
        return Ok(Limit(None));
    }
    micro_usd(value).map(|micro| Limit(Some(micro)))
}

fn quiet(value: &str) -> Result<Quiet, String> {
    if value == "none" {
        return Ok(Quiet(None));
    }
    serde_json::from_value(json!(value))
        .map(|kind| Quiet(Some(kind)))
        .map_err(|_| "Unbekannte Hinweisart.".into())
}

pub(crate) fn run(global: &GlobalArgs, args: PolicyArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(&args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(&home, &device, args.instance.as_deref()))?;
    let value = execute(&home, &target, &args.operation).map_err(|error| error.to_string())?;
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, value)
}

fn execute(home: &Path, target: &Target, operation: &Operation) -> Result<Value, HostError> {
    if let Operation::Share { access, confirm } = operation {
        let access = match access {
            ShareAccess::Read => Some(Access::Read),
            ShareAccess::Restrict => Some(Access::Restrict),
            ShareAccess::Manage => Some(Access::Manage),
            ShareAccess::Off => None,
        };
        return access::share(home, target, access, confirm.as_deref());
    }
    target.with_current_work_directory_at_live_epoch(|dir, catalog, record, epoch| {
        if active_device(target.remote_dir(), target.member())?.tier != PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        let desk = Desk {
            home,
            remote: target.remote_dir(),
            dir,
            catalog,
            record,
            epoch,
        };
        if matches!(operation, Operation::Show) {
            return Ok(desk.show());
        }
        require_local_writer(target)?;
        // The pin comes from the private receiver key of this gateway, which
        // this check compares with the record.
        if !crate::personal_uia_lifecycle::hosted_here(home, record) {
            return Err(HostError::Revoked);
        }
        let member = target.member();
        let device = digest(&(
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
        ))?;
        match operation {
            Operation::Set(args) => desk.set(args, device),
            Operation::Pause { confirm } => desk.pause(*confirm),
            Operation::Resume { confirm } => desk.resume(confirm.as_deref(), device),
            Operation::Show | Operation::Share { .. } => Err(HostError::Revoked),
        }
    })
}

/// The caller holds membership, epoch and catalog.
struct Desk<'a> {
    home: &'a Path,
    remote: &'a Path,
    dir: &'a File,
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    epoch: NonZeroU64,
}

impl Desk<'_> {
    fn show(&self) -> Value {
        let now = Timestamp::now();
        let view = remote::view(self.remote, self.dir, self.catalog, self.record, now);
        let revision = self
            .catalog
            .policy(self.record)
            .ok()
            .map(|policy| policy.revision);
        json!({
            "version": 1,
            "instance": self.record.instance.instance_id,
            "revision": revision,
            "policy": view,
            // Without a stored and readable policy no reply is metered.
            "chat_metered": revision.is_some_and(|revision| revision > 0),
            "notes": [
                "Themen begrenzen Recherchen und Gesprächsanstöße. Aufträge tragen kein Thema, für sie gelten Projekte und Sitzungen.",
                "Belege einer aktiven Recherche bleiben bis zu deren Ende.",
                "Eine Pause hält auch Erinnerungen an, aber nie bis über ihr Ende hinaus.",
            ],
        })
    }

    fn policy(&self) -> Result<PersonalUiaPolicy, HostError> {
        self.catalog
            .policy(self.record)
            .map_err(|_| HostError::Denied(UNREADABLE.into()))
    }

    fn pause(&self, confirm: bool) -> Result<Value, HostError> {
        let policy = self.policy()?;
        let mut value = json!({
            "version": 1,
            "instance": self.record.instance.instance_id,
            "action": "pause",
            "state": "unchanged",
            "revision": policy.revision,
            "paused": policy.paused,
        });
        if policy.paused {
            return Ok(value);
        }
        if !confirm {
            value["state"] = json!("preview");
            return Ok(value);
        }
        let host = self.record.lifecycle.host;
        if let Some(stored) = self.catalog.pause_policy(self.record, self.epoch, host)? {
            value["state"] = json!("applied");
            value["revision"] = json!(stored.revision);
        }
        value["paused"] = json!(true);
        Ok(value)
    }

    fn resume(&self, confirm: Option<&str>, device: ContentDigest) -> Result<Value, HostError> {
        let old = self.policy()?;
        let mut next = old.clone();
        next.paused = false;
        self.change(&old, next, confirm, device)
    }

    fn set(&self, args: &SetArgs, device: ContentDigest) -> Result<Value, HostError> {
        if args.reset_unreadable {
            return self.reset(args, device);
        }
        let old = self.policy()?;
        let mut next = old.clone();
        args.apply(&mut next, |path| {
            let tenant = &self.record.instance.scope.tenant;
            let workspace = resolve_workspace(self.home, tenant, path)?;
            Ok(project_id(workspace.canonical_root()))
        })?;
        self.change(&old, next, args.confirm.as_deref(), device)
    }

    fn change(
        &self,
        old: &PersonalUiaPolicy,
        next: PersonalUiaPolicy,
        confirm: Option<&str>,
        device: ContentDigest,
    ) -> Result<Value, HostError> {
        let next = change::advance(old, next).ok_or_else(|| HostError::Denied(UNCHANGED.into()))?;
        next.settings
            .validate()
            .map_err(|_| HostError::Denied(INVALID.into()))?;
        let exact = self.review("change", device, old.revision, &next)?;
        let mut value = json!({
            "version": 1,
            "state": "preview",
            "instance": self.record.instance.instance_id,
            "previous": shown(old),
            "next": shown(&next),
            "relaxes": change::relaxes(old, &next),
            "chat_metered": true,
        });
        match confirm {
            None => {
                let deletes = change::deletes(self.dir, self.record, old, &next);
                value["deletes"] = json!(deletes);
                value["confirmation"] = json!(exact);
            }
            Some(token) if token == exact.to_string() => {
                let host = self.record.lifecycle.host;
                self.catalog
                    .change_policy(self.record, old.revision, next, self.epoch, host)?;
                value["state"] = json!("applied");
            }
            Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
        }
        Ok(value)
    }

    fn reset(&self, args: &SetArgs, device: ContentDigest) -> Result<Value, HostError> {
        if args.names_a_field() {
            return Err(HostError::Denied(
                "Gib --reset-unreadable ohne andere Felder an.".into(),
            ));
        }
        if self.catalog.policy(self.record).is_ok() {
            return Err(HostError::Denied(
                "Die Richtlinie ist lesbar und braucht kein Zurücksetzen.".into(),
            ));
        }
        let next = PersonalUiaPolicy {
            paused: true,
            ..PersonalUiaPolicy::default()
        };
        let exact = self.review("reset", device, 0, &next)?;
        let mut value = json!({
            "version": 1,
            "state": "preview",
            "instance": self.record.instance.instance_id,
            "previous": Value::Null,
            "next": shown(&next),
        });
        match args.confirm.as_deref() {
            None => {
                value["next"]["revision"] = Value::Null;
                value["confirmation"] = json!(exact);
            }
            Some(token) if token == exact.to_string() => {
                let host = self.record.lifecycle.host;
                let stored = self.catalog.reset_policy(self.record, self.epoch, host)?;
                value["next"] = shown(&stored);
                value["state"] = json!("applied");
            }
            Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
        }
        Ok(value)
    }

    fn review(
        &self,
        action: &str,
        device: ContentDigest,
        expected: u64,
        next: &PersonalUiaPolicy,
    ) -> Result<ContentDigest, HostError> {
        digest(&(
            "harw.personal-uia.assistant-policy-change/v1",
            action,
            self.record,
            self.epoch,
            device,
            expected,
            next.paused,
            &next.settings,
            &next.zone,
        ))
    }
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable())
}

fn shown(policy: &PersonalUiaPolicy) -> Value {
    json!({
        "revision": policy.revision,
        "paused": policy.paused,
        "settings": policy.settings,
        "zone": policy.zone,
    })
}

/// None if the owner named none of the three forms.
fn listed<T>(rows: Vec<T>, any: bool, none: bool) -> Option<Option<Vec<T>>> {
    if any {
        Some(None)
    } else if none {
        Some(Some(Vec::new()))
    } else {
        (!rows.is_empty()).then_some(Some(rows))
    }
}

fn narrow<T: TryFrom<u64>>(limit: Limit) -> Result<Option<T>, HostError> {
    limit
        .0
        .map(|value| T::try_from(value).map_err(|_| HostError::Denied(INVALID.into())))
        .transpose()
}

impl SetArgs {
    fn names_a_field(&self) -> bool {
        let lists = [
            !self.topic.is_empty() || self.any_topic || self.no_topic,
            !self.source.is_empty() || self.any_source || self.no_source,
            !self.project.is_empty() || self.any_project || self.no_project,
            !self.session.is_empty() || self.any_session || self.no_session,
            !self.quiet.is_empty(),
        ];
        let limits = [
            self.model_calls,
            self.tokens,
            self.cost_usd,
            self.wall_secs,
            self.web_requests,
            self.wakes,
            self.concurrent,
            self.research_days,
            self.notice_days,
            self.memory_days,
        ];
        self.background.is_some()
            || self.memory_capture.is_some()
            || self.research.is_some()
            || self.zone.is_some()
            || lists.contains(&true)
            || limits.iter().any(Option::is_some)
    }

    /// Fields which are not named keep their value.
    fn apply(
        &self,
        policy: &mut PersonalUiaPolicy,
        project: impl Fn(&Path) -> Result<String, HostError>,
    ) -> Result<(), HostError> {
        if self.memory_days.is_some_and(|days| days.0.is_some()) {
            return Err(HostError::Denied(NO_MEMORY_RETENTION.into()));
        }
        if let Some(zone) = &self.zone {
            policy.zone = match zone.as_str() {
                "none" => None,
                name => {
                    TimeZone::get(name)
                        .map_err(|_| HostError::Denied("Unbekannte Zeitzone.".into()))?;
                    Some(name.to_owned())
                }
            };
        }
        self.apply_lists(&mut policy.settings, project)?;
        self.apply_limits(&mut policy.settings)
    }

    fn apply_lists(
        &self,
        settings: &mut AssistantPolicySettings,
        project: impl Fn(&Path) -> Result<String, HostError>,
    ) -> Result<(), HostError> {
        if let Some(background) = self.background {
            settings.background = match background {
                Background::Off => AssistantBackgroundMode::Off,
                Background::Observe => AssistantBackgroundMode::Observe,
                Background::ApprovedWork => AssistantBackgroundMode::ApprovedWork,
            };
        }
        if let Some(capture) = self.memory_capture {
            settings.memory_capture = capture == Switch::On;
        }
        if let Some(research) = self.research {
            settings.research = match research {
                Research::SuggestOnly => AssistantResearchMode::SuggestOnly,
                Research::Authorized => AssistantResearchMode::Authorized,
            };
        }
        if let Some(list) = listed(self.topic.clone(), self.any_topic, self.no_topic) {
            settings.topics = list;
        }
        if let Some(list) = listed(self.source.clone(), self.any_source, self.no_source) {
            settings.sources = list;
        }
        let projects = self
            .project
            .iter()
            .map(|path| project(path))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(list) = listed(projects, self.any_project, self.no_project) {
            settings.projects = list;
        }
        let sessions = self
            .session
            .iter()
            .map(|id| {
                SessionId::try_from_str(id)
                    .map_err(|_| HostError::Denied("Ungültige Sitzungs-ID.".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(list) = listed(sessions, self.any_session, self.no_session) {
            settings.sessions = list;
        }
        if !self.quiet.is_empty() {
            let kinds: Vec<_> = self.quiet.iter().filter_map(|kind| kind.0).collect();
            if !kinds.is_empty() && kinds.len() != self.quiet.len() {
                return Err(HostError::Denied(
                    "Gib --quiet none ohne andere Hinweisarten an.".into(),
                ));
            }
            settings.quiet_notices = kinds;
        }
        Ok(())
    }

    fn apply_limits(&self, settings: &mut AssistantPolicySettings) -> Result<(), HostError> {
        let budget = &mut settings.budget;
        if let Some(limit) = self.model_calls {
            budget.model_calls = narrow(limit)?;
        }
        if let Some(limit) = self.tokens {
            budget.tokens = limit.0;
        }
        if let Some(limit) = self.cost_usd {
            budget.cost_micro_usd = limit.0;
        }
        if let Some(limit) = self.wall_secs {
            budget.wall_seconds = limit.0;
        }
        if let Some(limit) = self.web_requests {
            budget.web_requests = narrow(limit)?;
        }
        if let Some(limit) = self.wakes {
            budget.wakes = narrow(limit)?;
        }
        if let Some(limit) = self.concurrent {
            budget.concurrent = narrow(limit)?;
        }
        if let Some(days) = self.research_days {
            settings.retention.research_days = narrow(days)?;
        }
        if let Some(days) = self.notice_days {
            settings.retention.notice_days = narrow(days)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{
        personal_uia_policy::tests::{EPOCH, TestResult, instance, store_policy},
        personal_uia_provision::{STORE, open_private},
    };

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        args: PolicyArgs,
    }

    fn parse(rest: &[&str]) -> Result<Operation, clap::Error> {
        let mut line = vec!["policy", "--device", "phone"];
        line.extend(rest);
        Ok(Line::try_parse_from(line)?.args.operation)
    }

    fn set(rest: &[&str]) -> TestResult<Box<SetArgs>> {
        let mut line = vec!["set"];
        line.extend(rest);
        match parse(&line)? {
            Operation::Set(args) => Ok(args),
            _ => Err("not a set".into()),
        }
    }

    #[test]
    fn only_named_fields_change() -> TestResult {
        let args = set(&[
            "--background",
            "observe",
            "--topic",
            "Garden",
            "--no-source",
            "--tokens",
            "0",
            "--cost-usd",
            "0.5",
            "--quiet",
            "research",
            "--zone",
            "Europe/Berlin",
        ])?;
        let mut policy = PersonalUiaPolicy::default();
        policy.settings.budget.wakes = Some(4);
        args.apply(&mut policy, |_| Err(HostError::NotFound))?;
        let settings = &policy.settings;
        assert!(settings.background == AssistantBackgroundMode::Observe);
        assert!(settings.memory_capture && settings.projects.is_none());
        assert_eq!(settings.topics, Some(vec!["Garden".to_owned()]));
        assert_eq!(settings.sources, Some(Vec::new()));
        assert_eq!(settings.budget.tokens, Some(0));
        assert_eq!(settings.budget.cost_micro_usd, Some(500_000));
        assert_eq!(settings.budget.wakes, Some(4));
        assert_eq!(settings.quiet_notices, [AssistantNoticeKind::Research]);
        assert_eq!(policy.zone.as_deref(), Some("Europe/Berlin"));

        let open = set(&[
            "--any-topic",
            "--any-source",
            "--wakes",
            "none",
            "--quiet",
            "none",
        ])?;
        open.apply(&mut policy, |_| Err(HostError::NotFound))?;
        assert!(policy.settings.topics.is_none() && policy.settings.sources.is_none());
        assert!(policy.settings.budget.wakes.is_none());
        assert!(policy.settings.quiet_notices.is_empty());
        Ok(())
    }

    #[test]
    fn contradictory_and_unavailable_settings_are_refused() -> TestResult {
        for invalid in [
            &["set", "--topic", "a", "--any-topic"][..],
            &["set", "--any-project", "--no-project"],
            &["set", "--tokens", "viel"],
            &["set", "--quiet", "loud"],
            &["share"],
            &["share", "--access", "write"],
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
        let mut policy = PersonalUiaPolicy::default();
        for refused in [
            &["--memory-days", "30"][..],
            &["--zone", "Nowhere/City"],
            &["--concurrent", "70000"],
            &["--quiet", "research", "--quiet", "none"],
            &["--project", "/untrusted"],
        ] {
            let args = set(refused)?;
            assert!(args.names_a_field());
            assert!(
                args.apply(&mut policy, |_| Err(HostError::NotFound))
                    .is_err(),
                "{refused:?}"
            );
        }
        assert!(!set(&["--reset-unreadable", "--confirm", "token"])?.names_a_field());
        Ok(())
    }

    #[test]
    fn a_change_needs_the_token_of_its_own_preview() -> TestResult {
        let (_root, remote, record) = instance()?;
        let dir = open_private(&remote)?;
        let catalog = PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?;
        let desk = Desk {
            home: &remote,
            remote: &remote,
            dir: &dir,
            catalog: &catalog,
            record: &record,
            epoch: EPOCH,
        };
        let device = ContentDigest::of(b"device");
        let mut args = set(&["--background", "off"])?;
        assert_eq!(desk.show()["chat_metered"], false);
        let preview = desk.set(&args, device)?;
        assert_eq!(preview["state"], "preview");
        assert_eq!(preview["chat_metered"], true);
        assert_eq!(preview["relaxes"], false);
        assert_eq!(preview["deletes"], Value::Null);
        assert_eq!(catalog.policy(&record)?.revision, 0);
        let token = preview["confirmation"].as_str().ok_or("token")?.to_owned();

        args.confirm = Some(token.clone());
        assert!(desk.set(&args, ContentDigest::of(b"other")).is_err());
        assert_eq!(desk.set(&args, device)?["state"], "applied");
        assert_eq!(catalog.policy(&record)?.revision, 1);
        assert_eq!(desk.show()["chat_metered"], true);
        // The same fields change nothing more, and the token is used up.
        assert!(desk.set(&args, device).is_err());

        assert_eq!(desk.pause(false)?["state"], "preview");
        assert_eq!(desk.pause(true)?["state"], "applied");
        assert_eq!(desk.pause(true)?["state"], "unchanged");
        let resume = desk.resume(None, device)?;
        assert_eq!(resume["relaxes"], true);
        assert!(desk.resume(Some(&token), device).is_err());
        let token = resume["confirmation"].as_str().ok_or("token")?;
        assert_eq!(desk.resume(Some(token), device)?["state"], "applied");
        assert!(!catalog.policy(&record)?.paused);
        Ok(())
    }

    #[test]
    fn a_reset_replaces_only_an_unreadable_policy_and_stays_paused() -> TestResult {
        let (_root, remote, record) = instance()?;
        store_policy(&remote, &record, |_| {})?;
        let dir = open_private(&remote)?;
        let root = remote.join(STORE).join("catalog");
        let catalog = PersonalUiaCatalog::open(&root)?;
        let desk = Desk {
            home: &remote,
            remote: &remote,
            dir: &dir,
            catalog: &catalog,
            record: &record,
            epoch: EPOCH,
        };
        let device = ContentDigest::of(b"device");
        let mut args = set(&["--reset-unreadable"])?;
        assert!(desk.set(&args, device).is_err());
        for entry in std::fs::read_dir(&root)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with(".policy-") && !name.ends_with(".lock") {
                std::fs::write(&path, b"{}")?;
            }
        }
        // Nothing else can change or pause it, because the work already stands.
        assert!(desk.set(&*set(&["--background", "off"])?, device).is_err());
        assert!(desk.pause(true).is_err());
        assert_eq!(desk.show()["revision"], Value::Null);
        assert_eq!(desk.show()["chat_metered"], false);
        let preview = desk.set(&args, device)?;
        args.confirm = preview["confirmation"].as_str().map(str::to_owned);
        assert_eq!(desk.set(&args, device)?["state"], "applied");
        assert!(catalog.policy(&record)?.paused);
        Ok(())
    }
}
