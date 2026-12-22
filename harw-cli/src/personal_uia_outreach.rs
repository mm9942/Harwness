//! Opt-in spontaneous personal conversation. A local owner authorizes a
//! topic, a bounded reflection may choose silence, and only the mounted
//! gateway can publish an opening. Explicit reminders use a separate inbox.

mod authority;
mod calendar;
mod driver;
mod feedback;
mod inbox;
mod kinds;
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

use std::{fs::File, path::Path};

use clap::{Args, Subcommand};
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
use inbox::Kind;
pub(crate) use inbox::{enqueue_reminder, withdraw_reminder};
use policy::{Outbox, State, Suppression, Timing, Topic};
pub(crate) use remote::install;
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
    /// Review or revoke remote contact controls, or the notice inbox with --notices,
    /// for this exact owner device. Neither includes the other.
    Share(remote::Args),
    /// Stop new openings and cancel queued or composing ones. Reminders are independent.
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
        if !self.low_risk || !self.allow_canonical_readership {
            return Err(HostError::Denied(
                "Bestätige die Eignung des Themas und die Leserschaft mit --low-risk und --allow-canonical-readership.".into(),
            ));
        }
        let time_error = |_| HostError::Protocol("Ruhezeiten als HH:MM angeben.".into());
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
                    let token = digest(&(
                        "harw.personal-uia.review-opening/v1", target.profile_name(),
                        target.directory_identity()?, epoch, store.data.revision, &auth, &timing,
                        "one_optional_question", "low_risk", "canonical_readers", "no_push",
                    ))?.to_string();
                    let applied = match &request.confirm {
                        None => false,
                        Some(value) if value == &token => true,
                        Some(_) => return Err(HostError::Denied(INVALID_CONFIRMATION.into())),
                    };
                    let event = store.data.issue(auth.clone(), timing.clone(), Timestamp::now())?;
                    if applied {
                        store.save()?;
                    }
                    Ok(json!({
                        "state": if applied { "enabled" } else { "preview" },
                        "instance": record.instance.instance_id, "device": target.member().device,
                        "occurrence": event, "topic": auth.topic,
                        "fact_revision": auth.fact_revision, "fact_digest": auth.fact_digest,
                        "persona_revision": auth.persona_revision, "definition": record.definition,
                        "config_revision": record.config_revision, "model": record.model_route,
                        "processor": auth.processor, "audience": "authorized_canonical_readers",
                        "timing": readable(&timing), "policy_revision": store.data.revision,
                        "max_attempts": 1, "push": false, "confirmation": (!applied).then_some(token),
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
                    "event": event, "reason": "owner_approved_remembered_topic",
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
            "occurrence": row.occurrence, "timing": readable(&row.timing), "outcome": outcome,
            "policy_revision": row.policy_revision, "attempted_at": row.attempted_at,
        }));
    }
    json!({
        "instance": record.instance.instance_id, "enabled": store.enabled,
        "policy_revision": store.revision, "paused_until": store.paused_until,
        "remote_device_policies": store.sharing.len(),
        "muted_topics": store.muted.len(), "openings": recent,
        "delivery": "canonical_chat_only", "reminders": "independent",
    })
}
