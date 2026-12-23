//! Local disclosure is opt-in for each device and never enables a background
//! interaction by itself. `manage` lets the device raise the contact mode after
//! its own review. Re-enrollment drops watch consent and rotates every handle.
use super::*;
use crate::{personal_uia_grant::Target, personal_uia_provision::INVALID_CONFIRMATION};
use harw_protocol::uia::{AssistantCapability, CoordinatorRef};
use harw_types::DeviceId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroize as _;

const DEVICES: usize = 32;

#[derive(Debug, clap::Args)]
pub(in crate::personal_uia_outreach) struct Args {
    /// Read timing metadata, allow stricter limits, also allow raising the
    /// contact mode, or revoke remote controls.
    #[arg(long, value_enum)]
    pub(super) access: Access,
    /// Share the notice inbox instead of the contact controls. Off by default.
    #[arg(long, conflicts_with = "allow_watch")]
    pub(super) notices: bool,
    /// Allow a foreground unread indicator for this device's own canonical chat.
    #[arg(long)]
    allow_watch: bool,
    /// Confirm the exact review on the current catalog and grant.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(super) enum Access {
    Read,
    Restrict,
    /// Also raise the mode, the research switch and the frequency, allow topics
    /// that have an outreach right for this device, and switch on the daily look
    /// back.
    Manage,
    Off,
}

/// Access to the contact policy. A share from before it existed has none.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ContactAccess {
    View,
    Raise,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::personal_uia_outreach) struct Share {
    pub(super) device: DeviceId,
    pub(super) binding: ContentDigest,
    pub(super) expires_at: Timestamp,
    pub(super) revision: NonZeroU64,
    pub(super) writable: bool,
    pub(super) can_watch: bool,
    pub(super) watching: bool,
    pub(super) key: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) contact: Option<ContactAccess>,
    /// Start of the host that a release until revoked was given at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) epoch: Option<NonZeroU64>,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

pub(in crate::personal_uia_outreach) fn valid_shares(rows: &[Share], revision: u64) -> bool {
    rows.len() <= DEVICES
        && rows.iter().enumerate().all(|(i, row)| {
            row.revision.get() <= revision
                && row.key != [0; 32]
                && (!row.watching || row.can_watch)
                && (!row.can_watch || row.writable)
                && (row.contact != Some(ContactAccess::Raise) || row.writable)
                && !rows[..i]
                    .iter()
                    .any(|other| other.device == row.device || other.revision == row.revision)
        })
}

pub(super) fn source(
    home: &Path,
    target: &Target,
    directory: &File,
    epoch: NonZeroU64,
) -> Result<Source, HostError> {
    let record = target.record();
    Ok(Source {
        home: home.to_owned(),
        remote: target.remote_dir().to_owned(),
        identity: target.directory_identity()?,
        profile: target.profile_name().to_owned(),
        instance: AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                epoch,
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
            },
        },
        directory: Arc::new(directory.try_clone()?),
    })
}

pub(in crate::personal_uia_outreach) fn manage(
    home: &Path,
    target: &Target,
    args: &Args,
) -> Result<Value, HostError> {
    if args.notices {
        return notices::manage_notices(home, target, args);
    }
    if args.allow_watch && !matches!(args.access, Access::Restrict | Access::Manage) {
        return Err(HostError::Protocol(
            "--allow-watch erfordert --access restrict oder manage.".into(),
        ));
    }
    let manages = args.access == Access::Manage;
    if args.access == Access::Off {
        // Withdrawal remains possible when the sender grant is gone.
        return target.with_current_work_directory(|dir, record| {
            super::super::authority::require_owner(target)?;
            let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
            let member = target.member();
            let review = digest(&(
                "harw.personal-uia.outreach.revoke/v1", owner(record, member)?,
                target.directory_identity()?, identity(dir)?, record, store.data.revision,
            ))?;
            let applied = confirmed(args, review)?;
            if applied {
                store.data.sharing.retain(|row| row.device != member.device);
                store.data.advance()?;
                store.save()?;
            }
            Ok(json!({
                "state": if applied {"applied"} else {"preview"},
                "access":args.access, "device":member.device, "instance": record.instance.instance_id,
                "policy_revision": store.data.revision, "confirmation": (!applied).then_some(review),
            }))
        });
    }
    target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
        let grant = target.current_send_grant()?;
        if !grant.capabilities.contains(&AssistantCapability::Discover) {
            return Err(HostError::Revoked);
        }
        let source = source(home, target, dir, epoch)?;
        let visit = Visit {
            source: &source, record, member: target.member(),
            revision: grant.revision, expires_at: grant.expires_at,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.current()?;
            let mut store = Transaction::<Outbox>::begin(dir, &record.instance)?;
            if manages && store.data.standing.as_ref().is_none_or(|row| row.quiet.is_none()) {
                return Err(HostError::Denied(
                    "Lege zuerst Ruhezeiten mit „outreach mode --time-zone … --quiet-from … --quiet-until …“ fest.".into(),
                ));
            }
            let revision = store.data.revision.checked_add(1).and_then(NonZeroU64::new).ok_or_else(invalid)?;
            let binding = visit.binding(RELEASE)?;
            let review = digest(&(
                "harw.personal-uia.outreach.grant/v2", binding, revision, args.access,
                args.allow_watch, "timing_and_contact_policy", "no_egress",
                if manages { "may_activate_contact" } else { "no_activation" },
            ))?;
            let applied = confirmed(args, review)?;
            if applied {
                let now = Timestamp::now();
                store.data.sharing.retain(|row| row.device != visit.member.device && row.expires_at > now);
                if store.data.sharing.len() >= DEVICES {
                    return Err(HostError::Busy("Zu viele aktive Gerätefreigaben.".into()));
                }
                let mut key = Zeroizing::new([0;32]);
                getrandom::fill(&mut key[..]).map_err(|_| invalid())?;
                store.data.sharing.push(Share {
                    device: visit.member.device.clone(), binding, expires_at: grant.expires_at, revision,
                    writable: args.access != Access::Read,
                    can_watch: args.allow_watch, watching: false, key: *key,
                    contact: Some(if manages { ContactAccess::Raise } else { ContactAccess::View }),
                    epoch: visit.lasting_epoch(),
                });
                store.data.advance()?;
                store.save_guarded(now, grant.expires_at, || visit.current().is_ok())?;
            }
            let report = json!({
                "state": if applied {"applied"} else {"preview"},
                "device": visit.member.device, "instance":record.instance.instance_id,
                "access": args.access, "sharing_revision": revision,
                "grant_revision":grant.revision, "expires_at":grant.expires_at, "coordinator_epoch":epoch,
                "disclosure": ["enabled","paused_until","active_contact_time_zones","quiet_hours","contact_expiry",
                    "contact_mode","research_initiative","interval","limits","topic_count_and_mute_state",
                    "contact_reason_topic_and_source","contact_topic_names",
                    "look_back_state_and_model"],
                "restrictions":args.access != Access::Read, "watch_allowed": args.allow_watch,
                "watch_source": "this_device_foreground_unread", "watching":false,
                "start_contact": manages, "new_recipients":false, "push":false, "model_access":false,
                "confirmation": (!applied).then_some(review),
            });
            Ok(super::super::readable_term(report, grant.expires_at))
        })
    })
}

pub(super) fn confirmed(args: &Args, expected: ContentDigest) -> Result<bool, HostError> {
    match &args.confirm {
        None => Ok(false),
        Some(value) if value == &expected.to_string() => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}
