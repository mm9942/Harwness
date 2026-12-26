//! Opt-in spontaneous personal conversation. A local owner authorizes a
//! topic, a bounded reflection may choose silence, and only the mounted
//! gateway can publish an opening. The standing contact mode decides whether
//! the assistant may also choose an occasion itself. Its quiet hours and
//! limits bind single approvals too. Explicit reminders use a separate inbox.

mod authority;
mod calendar;
mod driver;
mod feedback;
mod inbox;
mod kinds;
mod local;
pub(crate) mod notices;
mod policy;
mod reflection;
mod remote;
mod storage;
mod work;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use remote::fixture as remote_fixture;
#[cfg(test)]
pub(crate) use tests::simulate_receipt_loss;

#[cfg(test)]
use std::fs::File;
use std::path::Path;

use clap::{Args, Subcommand, ValueEnum};
use harw_ops::proactive::ContactMode;
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    cli::GlobalArgs, output::Printer, personal_uia_grant::Target,
    personal_uia_provision::INVALID_CONFIRMATION,
};

pub(crate) use calendar::CalendarContact;
pub(crate) use driver::tick;
pub(crate) use feedback::{Outlook as ContactOutlook, Signal as ContactFeedback};
use inbox::Kind;
pub(crate) use inbox::{enqueue_reminder, withdraw_reminder};
pub(crate) use local::install_proactive;
use policy::{
    AllowedTopic, Outbox, OutreachKind, Quiet, Rule, State, Suppression, Timing, Topic, Update,
};
pub(crate) use reflection::legacy_memory_review_evidence;
pub(crate) use remote::{install, install_contact};
use storage::{Transaction, invalid};

#[derive(Args, Debug)]
pub struct UiaOutreachArgs {
    /// Exact currently enrolled device.
    #[arg(long)]
    device: String,
    /// Exact named personal UIA instance.
    #[arg(long)]
    instance: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show contact policy, pending causes and recent outcomes without message bodies.
    Status,
    /// Review or authorize a low-risk remembered topic. No message is sent by this command.
    Enable(Enable),
    /// Show or change the standing contact mode and its limits. Less contact applies
    /// at once. More contact needs a preview and its confirmation.
    Mode(ModeArgs),
    /// Review or allow a remembered topic for the personal mode. This neither turns
    /// contact on nor sends a message.
    Allow(Allow),
    /// Withdraw a standing topic and what was queued because of it.
    Disallow(Topic),
    /// Review or revoke remote contact controls, or the notice inbox with --notices,
    /// for this exact owner device. Neither includes the other.
    Share(remote::Args),
    /// Show or change the daily look back. Turning it on needs a preview and its
    /// confirmation. Turning it off applies at once.
    Reflection(reflection::Args),
    /// Stop new openings and cancel queued or composing ones. A later approval turns on
    /// follow-ups only. Reminders are independent.
    Off,
    /// Defer optional conversations through this absolute RFC-3339 instant.
    Pause {
        #[arg(long)]
        until: String,
    },
    /// Silence this topic across all devices and cancel outstanding proposals.
    Mute(Topic),
    /// Remove the exclusion. No old proposal is revived.
    Unmute(Topic),
    /// Cancel a candidate by the occurrence displayed by status.
    Withdraw {
        #[arg(long)]
        occurrence: String,
    },
    /// Fetch delivered openings or separately requested reminders, oldest first.
    Inbox {
        #[arg(long, value_enum, default_value = "openings")]
        kind: Kind,
        /// Resume after this exact event from the previous page.
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Acknowledge one delivery on this device. --read also marks the user's copy read.
    Ack {
        #[arg(long, value_enum, default_value = "openings")]
        kind: Kind,
        #[arg(long)]
        event: String,
        #[arg(long)]
        read: bool,
    },
    /// Show the cause of one canonical assistant opening, without private reasoning.
    Why {
        #[arg(long)]
        event: String,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Mode {
    /// No contact without a request.
    Off,
    /// Only openings that the owner approved one by one.
    FollowUps,
    /// Also occasions the assistant chooses among the allowed topics.
    Personal,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Args, Debug)]
struct ModeArgs {
    #[arg(value_enum)]
    mode: Option<Mode>,
    /// Let the assistant share research without a request.
    #[arg(long, value_enum)]
    research: Option<Switch>,
    /// Minimum hours between optional attempts, 24–720.
    #[arg(long, value_parser = clap::value_parser!(u16).range(24..=720))]
    interval_hours: Option<u16>,
    /// Maximum attempts in any rolling week, 1–7.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=7))]
    weekly_limit: Option<u8>,
    /// IANA time zone for the standing quiet hours, e.g. Europe/Berlin.
    #[arg(long, requires_all = ["quiet_from", "quiet_until"])]
    time_zone: Option<String>,
    #[arg(long, requires = "time_zone")]
    quiet_from: Option<String>,
    #[arg(long, requires = "time_zone")]
    quiet_until: Option<String>,
    /// Reasons for which the assistant may write on its own, for example suggestion.
    #[arg(long, value_enum, value_delimiter = ',')]
    allow_kind: Vec<OutreachKind>,
    /// Reasons for which it may no longer write on its own.
    #[arg(long, value_enum, value_delimiter = ',')]
    stop_kind: Vec<OutreachKind>,
    /// Confirmation returned for exactly this preview and current policy revision.
    #[arg(long)]
    confirm: Option<String>,
}

impl ModeArgs {
    /// Quiet hours come first, because the wider contact choices require them.
    fn updates(&self) -> Result<Vec<Update>, HostError> {
        let mut updates = Vec::new();
        if let (Some(zone), Some(from), Some(until)) =
            (&self.time_zone, &self.quiet_from, &self.quiet_until)
        {
            updates.push(Update::Quiet(Some(Quiet {
                zone: zone.clone(),
                from: from.parse().map_err(time_error)?,
                until: until.parse().map_err(time_error)?,
            })));
        }
        updates.extend(self.interval_hours.map(Update::Interval));
        updates.extend(self.weekly_limit.map(|limit| Update::Weekly(Some(limit))));
        updates.extend(self.mode.map(|mode| {
            Update::Mode(match mode {
                Mode::Off => ContactMode::Off,
                Mode::FollowUps => ContactMode::FollowUps,
                Mode::Personal => ContactMode::Personal,
            })
        }));
        updates.extend(
            self.research
                .map(|value| Update::Research(matches!(value, Switch::On))),
        );
        let kinds = |kinds: &[OutreachKind], on: bool| {
            kinds
                .iter()
                .map(|kind| Update::Kind(*kind, on))
                .collect::<Vec<_>>()
        };
        updates.extend(kinds(&self.stop_kind, false));
        updates.extend(kinds(&self.allow_kind, true));
        Ok(updates)
    }
}

#[derive(Args, Debug)]
struct Allow {
    #[command(flatten)]
    topic: Topic,
    /// I reviewed the topic as non-sensitive and suitable for spontaneous contact.
    #[arg(long)]
    low_risk: bool,
    /// Allow the approved processor and all authorized readers of the canonical conversation.
    #[arg(long)]
    allow_canonical_readership: bool,
    /// Confirmation returned for exactly this preview and current policy revision.
    #[arg(long)]
    confirm: Option<String>,
}

fn reviewed(low_risk: bool, readership: bool) -> Result<(), HostError> {
    if !low_risk || !readership {
        return Err(HostError::Denied(
            "Bestätige die Eignung des Themas und die Leserschaft mit --low-risk und --allow-canonical-readership.".into(),
        ));
    }
    Ok(())
}

fn time_error(_: jiff::Error) -> HostError {
    HostError::Protocol("Ruhezeiten als HH:MM angeben.".into())
}

/// Accept exactly the confirmation of this preview.
fn accepted(confirm: Option<&str>, token: &str) -> Result<bool, HostError> {
    match confirm {
        None => Ok(false),
        Some(value) if value == token => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}

#[derive(Args, Debug)]
struct Enable {
    #[command(flatten)]
    topic: Topic,
    /// IANA time zone for quiet hours, e.g. Europe/Berlin.
    #[arg(long)]
    time_zone: String,
    #[arg(long, default_value = "22:00")]
    quiet_from: String,
    #[arg(long, default_value = "08:00")]
    quiet_until: String,
    /// Minimum hours between optional attempts, 24–168.
    #[arg(long, default_value_t = 24)]
    interval_hours: u16,
    /// Maximum attempts in any rolling week, 1–7.
    #[arg(long, default_value_t = 3)]
    weekly_limit: u8,
    /// Earliest eligible instant, RFC-3339. No guaranteed send.
    #[arg(long)]
    not_before: Option<String>,
    /// Absolute deadline within the device grant and all source disclosures. Omit it to
    /// keep the rule until revocation or until the first of these ends.
    #[arg(long)]
    expires_at: Option<String>,
    /// I reviewed the topic as non-sensitive and suitable for spontaneous contact.
    #[arg(long)]
    low_risk: bool,
    /// Allow the approved processor and all authorized readers of the canonical conversation.
    #[arg(long)]
    allow_canonical_readership: bool,
    /// Confirmation returned for exactly this preview and current policy revision.
    #[arg(long)]
    confirm: Option<String>,
}

impl Enable {
    fn timing(&self) -> Result<Timing, HostError> {
        reviewed(self.low_risk, self.allow_canonical_readership)?;
        if !(24..=168).contains(&self.interval_hours) {
            return Err(HostError::Protocol(
                "Der Mindestabstand einer Einzelfreigabe beträgt 24 bis 168 Stunden.".into(),
            ));
        }
        Ok(Timing {
            zone: self.time_zone.clone(),
            quiet_from: self.quiet_from.parse().map_err(time_error)?,
            quiet_until: self.quiet_until.parse().map_err(time_error)?,
            interval_hours: self.interval_hours,
            weekly_limit: self.weekly_limit,
            not_before: self.not_before.as_deref().map(timestamp).transpose()?,
            // Without a date the reviewed authorization supplies the deadline.
            expires_at: self
                .expires_at
                .as_deref()
                .map(timestamp)
                .transpose()?
                .unwrap_or(Timestamp::MAX),
        })
    }
}

fn timestamp(value: &str) -> Result<Timestamp, HostError> {
    value.parse().map_err(|_| {
        HostError::Protocol("Gib einen absoluten RFC-3339-Zeitpunkt mit Zeitzone an.".into())
    })
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| invalid())
}

fn owner(
    record: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
) -> Result<ContentDigest, HostError> {
    if record.instance.scope.user_id != member.user_id
        || record.instance.scope.tenant != member.tenant
        || member.key_fingerprint == [0; 32]
    {
        return Err(HostError::Revoked);
    }
    digest(&(
        "harw.personal-uia.inbox-device/v1",
        &record.instance,
        &record.canonical_session,
        &record.coordinator_node,
        record.coordinator_key,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
    ))
}

pub(crate) fn run(global: &GlobalArgs, args: UiaOutreachArgs) -> Result<(), String> {
    let value = execute(global, args)?;
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    Printer::new(global.output()).value(&text, value)
}

pub(crate) fn execute(global: &GlobalArgs, args: UiaOutreachArgs) -> Result<Value, String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global
        .profile
        .as_deref()
        .is_some_and(|selected| selected != profile)
    {
        return Err("Personal-UIA-Kontakt verwendet das aktive Gateway-Profil.".into());
    }
    let device = DeviceId::try_from_str(args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Die lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, Some(&args.instance)))?;
    if target.profile_name() != profile {
        return Err("Das aktive Gateway-Profil hat sich geändert.".into());
    }
    run_json(&home, &target, &args.command).map_err(|error| error.to_string())
}

/// Authority for status and safety controls only. Never open a topic,
/// reminder or conversation while enumerating available commands.
pub(crate) fn controls_for(target: &Target) -> Result<bool, HostError> {
    target.with_current_work_directory(|_, _| match authority::require_owner(target) {
        Ok(()) => Ok(true),
        Err(HostError::Denied(_)) => Ok(false),
        Err(error) => Err(error),
    })
}

fn run_json(home: &Path, target: &Target, command: &Command) -> Result<Value, HostError> {
    match command {
        Command::Share(args) => remote::manage(home, target, args),
        Command::Reflection(args) => reflection::manage(home, target, args),
        Command::Enable(request) => target.with_current_work_directory_at_live_epoch(
            |dir, _, record, epoch| {
                let mut timing = request.timing()?;
                authority::with_evidence(home, target, dir, record, &request.topic, |input| {
                    let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
                    let auth = input.authorization;
                    // Bound to the evidence, never to the clock: the preview and
                    // its confirmation must review the same deadline.
                    if request.expires_at.is_none() {
                        timing.expires_at = auth.expires_at;
                    }
                    // An approval turns contact on. The owner sees that here.
                    let activates = store.data.mode() == ContactMode::Off;
                    let mode = if activates { ContactMode::FollowUps } else { store.data.mode() };
                    let token = digest(&(
                        "harw.personal-uia.review-opening/v1", target.profile_name(),
                        target.directory_identity()?, epoch, store.data.revision, &auth, &timing,
                        "one_optional_question", "low_risk", "canonical_readers", "no_push", mode,
                    ))?.to_string();
                    let applied = accepted(request.confirm.as_deref(), &token)?;
                    let event = store.data.issue(auth.clone(), timing.clone(), Timestamp::now())?;
                    if applied {
                        store.save()?;
                    }
                    let mut report = json!({
                        "state": if applied { "enabled" } else { "preview" },
                        "instance": record.instance.instance_id, "device": target.member().device,
                        "occurrence": event, "topic": auth.topic,
                        "fact_revision": auth.fact_revision, "fact_digest": auth.fact_digest,
                        "persona_revision": auth.persona_revision, "definition": record.definition,
                        "config_revision": record.config_revision, "model": record.model_route,
                        "processor": auth.processor, "audience": "authorized_canonical_readers",
                        "timing": readable(&timing), "policy_revision": store.data.revision,
                        "max_attempts": 1, "push": false, "confirmation": (!applied).then_some(token),
                    });
                    if activates {
                        report["contact_mode"] = json!(mode);
                    }
                    Ok(report)
                })
            },
        ),
        Command::Mode(request) => target.with_current_work_directory(|dir, record| {
            authority::require_owner(target)?;
            let updates = request.updates()?;
            if updates.is_empty() {
                let store = storage::read::<Outbox>(dir, &record.instance)?;
                return Ok(status(&store, record));
            }
            let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
            let expected = store.data.revision;
            let change = store.data.revise(updates)?;
            let token = policy_review(
                target.profile_name(), target.directory_identity()?, record, expected, &store.data,
            )?;
            let confirmed = accepted(request.confirm.as_deref(), &token)?;
            let applied = change.changed && (!change.raises || confirmed);
            if change.changed {
                store.data.advance()?;
            }
            if applied {
                store.save()?;
            }
            let mut report = status(&store.data, record);
            report["state"] = json!(match (change.changed, applied) {
                (false, _) => "unchanged",
                (true, true) => "applied",
                (true, false) => "preview",
            });
            report["withdrawn"] = json!(change.withdrawn);
            report["confirmation"] = json!((change.changed && !applied).then_some(token));
            Ok(report)
        }),
        Command::Allow(request) => target.with_current_work_directory_at_live_epoch(
            |dir, _, record, epoch| {
                reviewed(request.low_risk, request.allow_canonical_readership)?;
                authority::with_evidence(home, target, dir, record, &request.topic, |input| {
                    let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
                    let auth = input.authorization;
                    let token = digest(&(
                        "harw.personal-uia.contact-topic/v1", target.profile_name(),
                        target.directory_identity()?, epoch, store.data.revision, &auth,
                        "standing_topic", "low_risk", "canonical_readers", "no_push",
                    ))?.to_string();
                    let applied = accepted(request.confirm.as_deref(), &token)?;
                    store.data.allow(AllowedTopic {
                        topic: auth.topic.clone(),
                        device: auth.device.clone(),
                        owner: auth.owner,
                    })?;
                    store.data.advance()?;
                    if applied {
                        store.save()?;
                    }
                    Ok(json!({
                        "state": if applied { "applied" } else { "preview" },
                        "instance": record.instance.instance_id, "device": auth.device,
                        "topic": auth.topic, "fact_revision": auth.fact_revision,
                        "processor": auth.processor, "audience": "authorized_canonical_readers",
                        "contact_mode": store.data.mode(), "policy_revision": store.data.revision,
                        "starts_contact": false, "push": false,
                        "confirmation": (!applied).then_some(token),
                    }))
                })
            },
        ),
        Command::Why { event } => target.with_current_work_directory_at_live_epoch(
            |dir, _, record, epoch| {
                let grant = target.current_send_grant()?;
                let row = target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
                    inbox::reconcile_pending(target, dir, record)?;
                    let store = storage::read::<Outbox>(dir, &record.instance)?;
                    let row = store.events.into_iter().find(|row| {
                        matches!(&row.state, State::Published { receipt } if receipt.id.as_str() == event)
                    }).ok_or(HostError::NotFound)?;
                    inbox::verify_opening(target, dir, record, &row)?;
                    Ok(row)
                })?;
                let auth = &row.authorization;
                let report = |reveal: bool| json!({
                    "event": event, "kind": row.kind(), "reason": match row.rule {
                        None => "owner_approved_remembered_topic",
                        Some(Rule::Personal) => "owner_allowed_standing_topic",
                        Some(Rule::ResearchInitiative) => "owner_allowed_research_initiative",
                    },
                    "policy_revision": row.policy_revision, "attempted_at": row.attempted_at,
                    "topic": reveal.then_some(&auth.topic), "fact_revision": reveal.then_some(auth.fact_revision),
                    "persona_revision": auth.persona_revision, "definition_revision": auth.definition_revision,
                    "config_revision": auth.config_revision, "audience": "authorized_canonical_readers",
                });
                // A topic name may itself be sensitive. A forgotten or revoked
                // source leaves only the generic historical explanation.
                if auth.owner == owner(record, target.member())? && auth.send_revision == grant.revision
                    && let Ok(details) = authority::with_evidence(
                        home, target, dir, record, &auth.topic, |input| {
                            Ok(report(input.authorization == *auth && Timestamp::now() < auth.expires_at))
                        },
                    )
                {
                    return Ok(details);
                }
                target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || Ok(report(false)))
            },
        ),
        Command::Inbox { .. } | Command::Ack { .. } => {
            target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
                let grant = target.current_send_grant()?;
                target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
                    if matches!(command, Command::Inbox { kind: Kind::Openings, .. }
                        | Command::Ack { kind: Kind::Openings, .. }) {
                        inbox::reconcile_pending(target, dir, record)?;
                    }
                    let result = match command {
                        Command::Inbox { kind, after, limit } => inbox::page(
                            target, dir, record, grant.revision, *kind, after.as_deref(), *limit,
                        ),
                        Command::Ack { kind, event, read } => inbox::acknowledge(
                            target, dir, record, grant.revision, *kind, event, *read,
                        ),
                        _ => Err(HostError::Revoked),
                    }?;
                    if Timestamp::now() >= grant.expires_at {
                        return Err(HostError::Revoked);
                    }
                    Ok(result)
                })
            })
        }
        _ => target.with_current_work_directory(|dir, record| {
            // Safety controls must remain usable without a working model,
            // source grant or live gateway.
            authority::require_owner(target)?;
            if matches!(command, Command::Status) {
                let store = storage::read::<Outbox>(dir, &record.instance)?;
                return Ok(status(&store, record));
            }
            let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
            match command {
                Command::Off => store.data.stop(),
                Command::Pause { until } => {
                    let until = timestamp(until)?;
                    if until <= Timestamp::now() {
                        return Err(HostError::Protocol("Die Pause muss in der Zukunft enden.".into()));
                    }
                    store.data.pause(until);
                }
                Command::Mute(topic) => store.data.mute(topic)?,
                Command::Unmute(topic) => { store.data.muted.remove(&topic.key()?); }
                Command::Disallow(topic) => {
                    topic.key()?;
                    store.data.disallow(topic);
                }
                Command::Withdraw { occurrence } => {
                    let id = occurrence.parse().map_err(|_| HostError::NotFound)?;
                    let index = store.data.index(id)?;
                    let row = &mut store.data.events[index];
                    if !row.state.cancellable() && !matches!(row.state, State::Suppressed { .. }) {
                        return Err(HostError::Denied(
                            "Der Beitrag wurde bereits veröffentlicht oder die Veröffentlichung muss abgeglichen werden.".into(),
                        ));
                    }
                    row.suppress(Suppression::Withdrawn);
                }
                _ => return Err(HostError::Revoked),
            }
            store.data.advance()?;
            store.save()?;
            Ok(status(&store.data, record))
        }),
    }
}

/// Binds a wider contact choice to the exact policy it leads to. The caller
/// has applied the change to `store`, but not yet advanced its revision.
fn policy_review(
    profile: &str,
    directory: (u64, u64),
    record: &PersonalUiaRecord,
    expected: u64,
    store: &Outbox,
) -> Result<String, HostError> {
    digest(&(
        "harw.personal-uia.contact-mode/v1",
        profile,
        directory,
        record,
        expected,
        store.mode(),
        &store.standing,
        store.paused_until,
        &store.muted,
    ))
    .map(|review| review.to_string())
}

fn readable(timing: &Timing) -> Value {
    readable_term(json!(timing), timing.expires_at)
}

/// For display only. The journal and the confirmation use the exact deadline.
fn readable_term(mut row: Value, expires_at: Timestamp) -> Value {
    if expires_at == Timestamp::MAX {
        row["expires_at"] = Value::Null;
        row["until_revoked"] = Value::Bool(true);
    }
    row
}

fn status(store: &Outbox, record: &PersonalUiaRecord) -> Value {
    let mut recent = Vec::new();
    for row in store
        .events
        .iter()
        .rev()
        .filter(|row| row.state.cancellable() || row.in_flight())
        .chain(
            store
                .events
                .iter()
                .rev()
                .filter(|row| !row.state.cancellable() && !row.in_flight())
                .take(16),
        )
    {
        let outcome = match &row.state {
            State::Published { receipt } => json!({"state": "published", "event": receipt.id}),
            State::Publishing { .. } => json!({"state": "publishing"}),
            state => json!(state),
        };
        recent.push(json!({
            "occurrence": row.occurrence, "kind": row.kind(), "timing": readable(&row.timing), "outcome": outcome,
            "policy_revision": row.policy_revision, "attempted_at": row.attempted_at,
        }));
    }
    let standing = store.standing.clone().unwrap_or_default();
    json!({
        "mode": store.mode(), "research_initiative": standing.research_initiative,
        "kinds": standing.kinds.clone().unwrap_or_else(|| [OutreachKind::TopicQuestion].into()),
        "interval_hours": standing.interval_hours, "weekly_limit": standing.weekly_limit,
        "quiet": standing.quiet, "allowed_topics": standing.topics.len(),
        "instance": record.instance.instance_id, "enabled": store.enabled,
        "policy_revision": store.revision, "paused_until": store.paused_until,
        "remote_device_policies": store.sharing.len(),
        "muted_topics": store.muted.len(), "openings": recent,
        "delivery": "canonical_chat_only", "reminders": "independent",
    })
}
