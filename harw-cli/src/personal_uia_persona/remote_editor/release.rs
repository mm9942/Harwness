//! Local release of the persona editor for one device. Without it a device
//! can read the persona but not change it. The release ends with the exact
//! device grant it was given for, and it holds no secret and no persona text.

use std::num::NonZeroU64;

use harw_session_host::membership::VerifiedUserMembership;
use harw_tui::i18n::tr_for;
use harw_types::DeviceId;
use serde::Serialize;

use super::*;
use crate::{
    personal_uia_cycle::require_local_writer, personal_uia_grant::GrantTerm,
    personal_uia_provision::INVALID_CONFIRMATION,
};

const FILE: &str = ".personal-persona-editors.json";
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_ROWS: usize = 32;
const VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Access {
    /// The device can preview and apply changes until its grant ends.
    Edit,
    /// The device can only read the persona and its history.
    Off,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    device: DeviceId,
    binding: ContentDigest,
    expires_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    version: u8,
    rows: Vec<Row>,
}

impl Rows {
    fn hold(&self, device: &DeviceId, binding: ContentDigest, now: Timestamp) -> bool {
        self.rows
            .iter()
            .any(|row| row.device == *device && row.binding == binding && now < row.expires_at)
    }
}

impl Default for Rows {
    fn default() -> Self {
        Self {
            version: VERSION,
            rows: Vec::new(),
        }
    }
}

/// Everything that a release stays bound to. A coordinator restart, another
/// model route or a new definition does not end it. A new device grant or a
/// new enrolment does.
pub(super) struct Holder<'a> {
    pub(super) profile: &'a str,
    pub(super) remote: (u64, u64),
    pub(super) directory: (u64, u64),
    pub(super) record: &'a PersonalUiaRecord,
    pub(super) member: &'a VerifiedUserMembership,
    pub(super) revision: NonZeroU64,
    pub(super) expires_at: Timestamp,
}

impl Holder<'_> {
    pub(super) fn binding(&self) -> Result<ContentDigest, HostError> {
        let member = self.member;
        digest(&(
            "harw.personal-uia.persona-editor.release/v1",
            (self.profile, self.remote, self.directory),
            (
                &self.record.instance,
                &self.record.coordinator_node,
                self.record.coordinator_key,
                &self.record.canonical_session,
            ),
            (
                &member.tenant,
                &member.user_id,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ),
            (self.revision, self.expires_at),
        ))
    }
}

/// None for a file with invalid content. It releases nothing.
fn load(instance: &File) -> Result<Option<Rows>, HostError> {
    let Some(bytes) = store::read_private(instance, FILE, MAX_FILE_BYTES)? else {
        return Ok(Some(Rows::default()));
    };
    let Ok(rows) = serde_json::from_slice::<Rows>(&bytes) else {
        return Ok(None);
    };
    let repeated = rows.rows.iter().enumerate().any(|(i, row)| {
        rows.rows[..i]
            .iter()
            .any(|other| other.device == row.device)
    });
    let valid = rows.version == VERSION && rows.rows.len() <= MAX_ROWS && !repeated;
    Ok(valid.then_some(rows))
}

fn unreadable(language: UiLanguage) -> HostError {
    HostError::Storage(
        tr_for(
            language,
            "personal.persona_remote_unreadable",
            "The rights for remote editing of the Persona cannot be read or saved.",
        )
        .into(),
    )
}

/// Read only and without a lock, so a check inside a commit can call it.
pub(super) fn held(
    instance: &File,
    device: &DeviceId,
    binding: ContentDigest,
    now: Timestamp,
) -> Result<bool, HostError> {
    Ok(load(instance)?.is_some_and(|rows| rows.hold(device, binding, now)))
}

/// Replace the row of one device while no persona commit can run.
pub(super) fn set(
    instance: &File,
    device: &DeviceId,
    release: Option<(ContentDigest, Timestamp)>,
    now: Timestamp,
    language: UiLanguage,
) -> Result<(), HostError> {
    let _lock = store::write_lock(instance)?;
    let mut rows = match load(instance) {
        Ok(Some(rows)) => rows,
        // An unreadable file releases nothing, so a withdrawal may replace it.
        Ok(None) | Err(_) if release.is_none() => Rows::default(),
        Ok(None) => return Err(unreadable(language)),
        Err(error) => return Err(error),
    };
    rows.rows
        .retain(|row| row.device != *device && now < row.expires_at);
    if let Some((binding, expires_at)) = release {
        if rows.rows.len() >= MAX_ROWS {
            return Err(HostError::Busy(
                tr_for(
                    language,
                    "personal.persona_remote_full",
                    "Too many devices already have the right to edit this Persona.",
                )
                .into(),
            ));
        }
        rows.rows.push(Row {
            device: device.clone(),
            binding,
            expires_at,
        });
    }
    let bytes = serde_json::to_vec(&rows).map_err(|_| unreadable(language))?;
    store::write_private(instance, FILE, &bytes)
}

fn confirmed(confirm: Option<&str>, expected: ContentDigest) -> Result<bool, HostError> {
    match confirm {
        None => Ok(false),
        Some(value) if value == expected.to_string() => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}

/// Preview or confirm the release of this device on the coordinator itself.
pub(crate) fn manage(
    home: &Path,
    target: &Target,
    access: Access,
    confirm: Option<&str>,
) -> Result<Value, String> {
    let language = language(home);
    match access {
        Access::Edit => share(language, target, confirm),
        Access::Off => withdraw(language, target, confirm),
    }
    .map_err(|error| error.to_string())
}

/// Withdrawal remains possible when the sender grant is gone.
fn withdraw(
    language: UiLanguage,
    target: &Target,
    confirm: Option<&str>,
) -> Result<Value, HostError> {
    target.with_current_work_directory(|directory, record| {
        let member = target.member();
        let review = digest(&(
            "harw.personal-uia.persona-editor.revoke/v1",
            target.profile_name(),
            target.directory_identity()?,
            identity(directory)?,
            &record.instance,
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
        ))?;
        let applied = confirmed(confirm, review)?;
        if applied {
            set(directory, &member.device, None, Timestamp::now(), language)?;
        }
        Ok(json!({
            "state": if applied { "applied" } else { "preview" },
            "access": Access::Off, "device": member.device,
            "instance": record.instance.instance_id,
            "confirmation": (!applied).then_some(review),
        }))
    })
}

fn share(language: UiLanguage, target: &Target, confirm: Option<&str>) -> Result<Value, HostError> {
    target.with_current_work_directory_at_live_epoch(|directory, _, record, epoch| {
        let member = target.member();
        require_local_writer(target)?;
        require_delegate_owner(target.remote_dir(), member)?;
        let grant = target.current_send_grant()?;
        require_permanent_owner(target.remote_dir(), member, grant.expires_at)?;
        let holder = Holder {
            profile: target.profile_name(),
            remote: target.directory_identity()?,
            directory: identity(directory)?,
            record,
            member,
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        let binding = holder.binding()?;
        let already = load(directory)?
            .ok_or_else(|| unreadable(language))?
            .hold(&member.device, binding, Timestamp::now());
        let review = digest(&(
            "harw.personal-uia.persona-editor.grant/v1",
            binding,
            already,
        ))?;
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            let applied = confirmed(confirm, review)?;
            if applied {
                let now = Timestamp::now();
                set(
                    directory,
                    &member.device,
                    Some((binding, grant.expires_at)),
                    now,
                    language,
                )?;
            }
            let mut report = json!({
                "state": if applied { "applied" } else { "preview" },
                "access": Access::Edit, "device": member.device,
                "instance": record.instance.instance_id,
                "grant_revision": grant.revision, "already_released": already,
                "allows": ["preview", "edit", "restore", "import"],
                "confirmation": (!applied).then_some(review),
            });
            if let (Some(report), Value::Object(term)) = (
                report.as_object_mut(),
                json!(GrantTerm::new(Some(grant.expires_at))),
            ) {
                report.extend(term);
            }
            report["ends_with"] = json!(tr_for(
                language,
                "personal.persona_remote_ends",
                "The right also ends with a new device grant, a new enrolment, or when the device is no longer an owner device.",
            ));
            Ok(report)
        })
    })
}
