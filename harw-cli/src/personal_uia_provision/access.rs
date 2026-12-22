//! The local right of one owner device to create, update and retire personal
//! assistants of its owner. It is off by default, only the local owner command
//! gives it, and it has no expiry. It is stored apart from the device grants,
//! because no assistant exists yet for a creation. Neither the right to pause
//! and resume nor the management of devices includes it. A right from before
//! updates existed never covers them, so the owner has to give it again.

use std::{
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use clap::ValueEnum;
use harw_config::UiLanguage;
use harw_session_host::{
    HostError, membership::VerifiedUserMembership, uia_grants::AssistantMembershipGate as _,
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, DeviceId};
use serde::{Deserialize, Serialize};
use serde_json::json;
use zeroize::{Zeroize as _, Zeroizing};

use super::{
    INVALID_CONFIRMATION, STORAGE_ERROR,
    files::{self, digest},
    lock_current_remote, open_private,
};
use crate::{
    admin::{audit, membership::Registry},
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::require_delegate_owner,
    personal_uia_workbench::setup::identity,
};

/// Never start this name with a prefix that blocks a retirement.
const FILE: &str = "provisioning-access-v1.json";
const DEVICES: usize = 32;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Exakte Geräte-ID eines Owner-Geräts mit approve.
    #[arg(long)]
    device: String,
    /// allow erlaubt das Anlegen, Aktualisieren und Stilllegen bis zum Widerruf,
    /// off widerruft es.
    #[arg(long, value_enum)]
    access: Access,
    /// Bestätigungscode aus der Vorschau.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Access {
    Allow,
    Off,
}

/// The right of one device. It carries no Debug, because `key` signs reviews.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Share {
    device: DeviceId,
    pub(super) binding: ContentDigest,
    pub(super) revision: NonZeroU64,
    pub(super) key: [u8; 32],
    /// Absent in a right whose confirmation did not name updates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) updates: bool,
}

impl Drop for Share {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    revision: u64,
    rows: Vec<Share>,
}

impl State {
    fn load(remote: &File) -> Result<Self, HostError> {
        let Some(state) = files::load::<Self>(remote, FILE)? else {
            return Ok(Self {
                version: 1,
                revision: 0,
                rows: Vec::new(),
            });
        };
        let valid = state.version == 1
            && state.rows.len() <= DEVICES
            && state.rows.iter().enumerate().all(|(index, row)| {
                row.revision.get() <= state.revision
                    && row.key != [0; 32]
                    && !state.rows[..index]
                        .iter()
                        .any(|other| other.device == row.device || other.revision == row.revision)
            });
        valid.then_some(state).ok_or_else(files::unreadable)
    }

    fn next(&self) -> Result<NonZeroU64, HostError> {
        self.revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(HostError::Revoked)
    }
}

/// The opened private directory of one profile.
struct Site {
    profile: String,
    path: PathBuf,
    remote: File,
}

/// What a change does, or would do after its confirmation.
#[derive(Debug, Eq, PartialEq)]
enum Outcome {
    Preview {
        confirmation: ContentDigest,
        revision: NonZeroU64,
    },
    Applied {
        revision: NonZeroU64,
    },
    /// There was nothing to withdraw.
    Absent,
}

/// The exact enrollment. A new enrollment or another profile directory ends
/// the right. The coordinator epoch is left out, so a restart keeps it.
fn binding(
    profile: &str,
    remote: &File,
    member: &VerifiedUserMembership,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.provisioning-binding/v1",
        profile,
        identity(remote)?,
        &member.user_id,
        &member.tenant,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
    ))
}

/// The current right of this device with a guard which excludes a withdrawal
/// for as long as it is held. Every use asks again.
pub(super) fn admitted(
    profile: &str,
    path: &Path,
    remote: &File,
    member: &VerifiedUserMembership,
    expected: Option<NonZeroU64>,
) -> Result<(Share, File), HostError> {
    require_delegate_owner(path, member).map_err(|_| HostError::Revoked)?;
    let guard = files::shared(remote, FILE)?.ok_or(HostError::Revoked)?;
    let share = State::load(remote)?
        .rows
        .into_iter()
        .find(|row| {
            row.device == member.device && expected.is_none_or(|revision| row.revision == revision)
        })
        .ok_or(HostError::Revoked)?;
    if share.binding != binding(profile, remote, member)? {
        return Err(HostError::Revoked);
    }
    Ok((share, guard))
}

fn confirmed(given: Option<&str>, expected: ContentDigest) -> Result<bool, HostError> {
    match given {
        None => Ok(false),
        Some(value) if value == expected.to_string() => Ok(true),
        Some(_) => Err(HostError::Denied(INVALID_CONFIRMATION.into())),
    }
}

impl Site {
    /// None for a preview, which must not even create a lock file.
    fn writer(&self, confirm: Option<&str>) -> Result<Option<File>, HostError> {
        confirm
            .is_some()
            .then(|| files::exclusive(&self.remote, FILE))
            .transpose()
    }

    /// Allowing again gives a new revision and a new key, so every review
    /// under the earlier right ends.
    fn allow(
        &self,
        member: &VerifiedUserMembership,
        confirm: Option<&str>,
    ) -> Result<Outcome, HostError> {
        require_delegate_owner(&self.path, member)?;
        let _writer = self.writer(confirm)?;
        let mut state = State::load(&self.remote)?;
        let revision = state.next()?;
        let binding = binding(&self.profile, &self.remote, member)?;
        let confirmation = digest(&(
            "harw.personal-uia.provisioning-access/v2",
            binding,
            revision,
            Access::Allow,
        ))?;
        if !confirmed(confirm, confirmation)? {
            return Ok(Outcome::Preview {
                confirmation,
                revision,
            });
        }
        state.rows.retain(|row| row.device != member.device);
        if state.rows.len() >= DEVICES {
            return Err(HostError::Busy("Zu viele Geräte mit diesem Recht.".into()));
        }
        let mut key = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut key[..]).map_err(|_| files::unreadable())?;
        state.rows.push(Share {
            device: member.device.clone(),
            binding,
            revision,
            key: *key,
            updates: true,
        });
        state.revision = revision.get();
        files::save(&self.remote, FILE, &state, || {
            require_delegate_owner(&self.path, member).is_ok()
        })?;
        Ok(Outcome::Applied { revision })
    }

    /// Works by the device ID alone, so the right of a device that is no
    /// longer enrolled or no longer an owner can always be withdrawn.
    fn withdraw(&self, device: &DeviceId, confirm: Option<&str>) -> Result<Outcome, HostError> {
        let _writer = self.writer(confirm)?;
        let mut state = State::load(&self.remote)?;
        let Some(row) = state.rows.iter().find(|row| row.device == *device) else {
            return Ok(Outcome::Absent);
        };
        let revision = state.next()?;
        let confirmation = digest(&(
            "harw.personal-uia.provisioning-access/v1",
            row.binding,
            revision,
            Access::Off,
        ))?;
        if !confirmed(confirm, confirmation)? {
            return Ok(Outcome::Preview {
                confirmation,
                revision,
            });
        }
        state.rows.retain(|row| row.device != *device);
        state.revision = revision.get();
        files::save(&self.remote, FILE, &state, || true)?;
        Ok(Outcome::Applied { revision })
    }
}

/// Preview the right of one device, or apply exactly the previewed change.
pub(crate) fn run(global: &GlobalArgs, args: Args) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(&args.device).map_err(|_| "Ungültige Geräte-ID.")?;
    let path = crate::session_serve_remote::remote_state_dir(&home)?;
    let site = Site {
        profile: harw_home::active_profile_name(&home),
        remote: open_private(&path).map_err(|_| STORAGE_ERROR)?,
        path,
    };
    let confirm = args.confirm.as_deref();
    let outcome = match args.access {
        Access::Allow => allow_enrolled(&site, &device, confirm),
        Access::Off => site
            .withdraw(&device, confirm)
            .map_err(|error| error.to_string()),
    };
    if confirm.is_some() {
        let (state, revision) = match &outcome {
            Ok(Outcome::Applied { revision }) => (
                match args.access {
                    Access::Allow => "allowed",
                    Access::Off => "withdrawn",
                },
                Some(revision.get()),
            ),
            Ok(Outcome::Absent) => ("absent", None),
            Ok(Outcome::Preview { .. }) | Err(_) => ("failed", None),
        };
        audit::record(
            &home,
            "assistant_provisioning_access",
            "local",
            json!({"outcome": state, "revision": revision}),
        );
    }
    let outcome = outcome?;
    // The change is already stored. An unreadable language setting must not
    // turn that into a failure.
    let language = crate::onboarding::setup_language(&home).unwrap_or(UiLanguage::English);
    let (state, revision, confirmation) = match &outcome {
        Outcome::Preview {
            confirmation,
            revision,
        } => ("preview", Some(revision.get()), Some(confirmation)),
        Outcome::Applied { revision } => ("applied", Some(revision.get()), None),
        Outcome::Absent => ("absent", None, None),
    };
    Printer::new(global.output()).value(
        &text(language, args.access, device.as_str(), &outcome),
        json!({
            "version": 1, "state": state, "access": args.access, "device": device,
            "provisioning_revision": revision, "until_revoked": args.access == Access::Allow,
            "creates_and_retires": args.access == Access::Allow,
            "updates": args.access == Access::Allow,
            "chat_right": false, "work_right": false, "model_right": false,
            "confirmation": confirmation,
        }),
    )
}

fn allow_enrolled(
    site: &Site,
    device: &DeviceId,
    confirm: Option<&str>,
) -> Result<Outcome, String> {
    let registry = Registry::open(site.path.clone())?;
    let member = registry.owner_provisioning_membership(device)?;
    let _policy = lock_current_remote(&site.path, &site.remote)?;
    let mut outcome = None;
    registry
        .with_current_member(&member, &mut || {
            outcome = Some(site.allow(&member, confirm)?);
            Ok(())
        })
        .map_err(|error| error.to_string())?;
    outcome.ok_or_else(|| STORAGE_ERROR.into())
}

/// A device ID as one argument of a shell command.
fn quoted(device: &str) -> String {
    let plain = device
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'));
    if plain {
        device.to_owned()
    } else {
        format!("'{}'", device.replace('\'', r"'\''"))
    }
}

fn text(language: UiLanguage, access: Access, device: &str, outcome: &Outcome) -> String {
    let shown = device.escape_default().to_string();
    let named = [("device", shown.as_str())];
    let effect = match (outcome, access) {
        (Outcome::Absent, _) => {
            return tr_for(
                language,
                "uia_provisioning.access_absent",
                "This device has no right to add, update or retire UIAs. Nothing was changed.",
            )
            .to_owned();
        }
        (Outcome::Applied { .. }, Access::Allow) => {
            return tr_args_for(
                language,
                "uia_provisioning.access_allowed",
                "{device} can now add, update and retire your UIAs until you revoke this right.",
                &named,
            );
        }
        (Outcome::Applied { .. }, Access::Off) => {
            return tr_args_for(
                language,
                "uia_provisioning.access_withdrawn",
                "{device} can no longer add, update or retire UIAs.",
                &named,
            );
        }
        (Outcome::Preview { .. }, Access::Allow) => tr_args_for(
            language,
            "uia_provisioning.access_allow_preview",
            "{device} would be allowed to add, update and retire UIAs of this owner. This gives no right to chats, work or models. It lasts until you revoke it. The rights to pause and resume or to manage devices do not include it.",
            &named,
        ),
        (Outcome::Preview { .. }, Access::Off) => tr_args_for(
            language,
            "uia_provisioning.access_off_preview",
            "{device} would lose the right to add, update and retire UIAs. Existing UIAs stay as they are.",
            &named,
        ),
    };
    let Outcome::Preview { confirmation, .. } = outcome else {
        return effect;
    };
    if device.chars().any(char::is_control) {
        return effect;
    }
    let access = match access {
        Access::Allow => "allow",
        Access::Off => "off",
    };
    let command = format!(
        "harw uia provisioning --device {} --access {access} --confirm {confirmation}",
        quoted(device)
    );
    let next = tr_args_for(
        language,
        "uia_provisioning.access_confirm",
        "Nothing was changed yet. Confirm with: {command}",
        &[("command", command.as_str())],
    );
    format!("{effect}\n{next}")
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_node_listener::{DeviceRecord, DeviceRegistry};
    use harw_types::{NodeId, PermissionTier, TenantId};

    use super::*;
    use crate::test_support::{TestResult, ctx};

    pub(in super::super) fn member(device: &str) -> TestResult<VerifiedUserMembership> {
        Ok(VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: TenantId::try_from_str("tenant").map_err(ctx("tenant"))?,
            device: DeviceId::try_from_str(device).map_err(ctx("device"))?,
            node: NodeId::try_from_str(format!("{device}-node")).map_err(ctx("node"))?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        })
    }

    pub(in super::super) fn enroll(
        root: &Path,
        member: &VerifiedUserMembership,
        tier: PermissionTier,
        approve_optin: bool,
    ) -> TestResult {
        DeviceRegistry::new(root)
            .enroll(&DeviceRecord {
                node_id: member.node.clone(),
                device: member.device.clone(),
                tenant: member.tenant.clone(),
                tier,
                revoked: false,
                label: "fixture".into(),
                approve_optin,
            })
            .map_err(ctx("enroll device"))
    }

    fn site(root: &Path) -> TestResult<Site> {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
            .map_err(ctx("private root"))?;
        Ok(Site {
            profile: "default".into(),
            path: root.to_owned(),
            remote: open_private(root).map_err(ctx("open root"))?,
        })
    }

    fn token(outcome: &Outcome) -> Option<String> {
        match outcome {
            Outcome::Preview { confirmation, .. } => Some(confirmation.to_string()),
            _ => None,
        }
    }

    fn allowed(site: &Site, member: &VerifiedUserMembership) -> TestResult<Outcome> {
        let preview = site.allow(member, None).map_err(ctx("preview"))?;
        site.allow(member, token(&preview).as_deref())
            .map_err(ctx("confirm"))
    }

    fn admits(site: &Site, member: &VerifiedUserMembership, revision: Option<u64>) -> bool {
        admitted(
            &site.profile,
            &site.path,
            &site.remote,
            member,
            revision.and_then(NonZeroU64::new),
        )
        .is_ok()
    }

    fn written(root: &Path) -> TestResult<bool> {
        Ok(std::fs::read_dir(root)
            .map_err(ctx("list root"))?
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("provisioning")
            }))
    }

    #[test]
    fn the_right_is_off_until_exactly_its_preview_is_confirmed() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let site = site(root.path())?;
        let phone = member("phone")?;
        enroll(root.path(), &phone, PermissionTier::Owner, true)?;
        assert!(!admits(&site, &phone, None));
        let preview = site.allow(&phone, None).map_err(ctx("preview"))?;
        assert!(!written(root.path())?);
        assert!(site.allow(&phone, Some("wrong")).is_err());
        assert!(!root.path().join(FILE).exists());
        assert!(!admits(&site, &phone, None));
        let one = NonZeroU64::MIN;
        assert_eq!(
            site.allow(&phone, token(&preview).as_deref())
                .map_err(ctx("confirm"))?,
            Outcome::Applied { revision: one }
        );
        assert!(admits(&site, &phone, None) && admits(&site, &phone, Some(1)));
        // The used confirmation names the earlier revision.
        assert!(site.allow(&phone, token(&preview).as_deref()).is_err());
        Ok(())
    }

    #[test]
    fn only_a_right_given_for_updates_covers_them() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let site = site(root.path())?;
        let phone = member("phone")?;
        enroll(root.path(), &phone, PermissionTier::Owner, true)?;
        let updates = || -> TestResult<bool> {
            admitted(&site.profile, &site.path, &site.remote, &phone, None)
                .map(|(share, _)| share.updates)
                .map_err(ctx("current right"))
        };
        let binding = binding(&site.profile, &site.remote, &phone).map_err(ctx("binding"))?;
        // A row from before updates existed.
        let old = json!({
            "version": 1,
            "revision": 1,
            "rows": [{"device": "phone", "binding": binding, "revision": 1, "key": vec![7_u8; 32]}],
        });
        drop(files::exclusive(&site.remote, FILE).map_err(ctx("lock"))?);
        files::save(&site.remote, FILE, &old, || true).map_err(ctx("store"))?;
        assert!(!updates()?);

        // A code whose preview did not name updates gives nothing.
        let earlier = digest(&(
            "harw.personal-uia.provisioning-access/v1",
            binding,
            2,
            Access::Allow,
        ))
        .map_err(ctx("earlier code"))?;
        assert!(site.allow(&phone, Some(&earlier.to_string())).is_err());
        assert!(!updates()?);
        allowed(&site, &phone)?;
        assert!(updates()?);
        Ok(())
    }

    #[test]
    fn only_an_owner_device_with_approve_can_get_or_use_the_right() -> TestResult {
        for (tier, approve) in [
            (PermissionTier::Owner, false),
            (PermissionTier::Maintainer, true),
        ] {
            let root = tempfile::tempdir().map_err(ctx("root"))?;
            let site = site(root.path())?;
            let phone = member("phone")?;
            enroll(root.path(), &phone, tier, approve)?;
            assert!(site.allow(&phone, None).is_err());
        }
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let site = site(root.path())?;
        let phone = member("phone")?;
        enroll(root.path(), &phone, PermissionTier::Owner, true)?;
        allowed(&site, &phone)?;
        DeviceRegistry::new(root.path())
            .set_tier(&phone.device, PermissionTier::Maintainer)
            .map_err(ctx("demote"))?;
        assert!(!admits(&site, &phone, None));
        // The withdrawal still works for the demoted device.
        let preview = site
            .withdraw(&phone.device, None)
            .map_err(ctx("withdrawal preview"))?;
        site.withdraw(&phone.device, token(&preview).as_deref())
            .map_err(ctx("withdraw"))?;
        assert_eq!(
            site.withdraw(&phone.device, None)
                .map_err(ctx("nothing left"))?,
            Outcome::Absent
        );
        Ok(())
    }

    #[test]
    fn a_new_enrollment_ends_the_right_and_each_change_moves_the_revision() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let site = site(root.path())?;
        let phone = member("phone")?;
        enroll(root.path(), &phone, PermissionTier::Owner, true)?;
        allowed(&site, &phone)?;
        let mut again = phone.clone();
        again.issued_revision += 1;
        assert!(!admits(&site, &again, None));
        assert_eq!(
            allowed(&site, &phone)?,
            Outcome::Applied {
                revision: NonZeroU64::new(2).unwrap_or(NonZeroU64::MIN)
            }
        );
        assert!(!admits(&site, &phone, Some(1)) && admits(&site, &phone, Some(2)));
        let preview = site
            .withdraw(&phone.device, None)
            .map_err(ctx("withdrawal preview"))?;
        let guard = admitted(&site.profile, &site.path, &site.remote, &phone, None)
            .map_err(ctx("current use"))?;
        // A running use excludes the withdrawal instead of racing with it.
        assert!(matches!(
            site.withdraw(&phone.device, token(&preview).as_deref()),
            Err(HostError::Busy(_))
        ));
        drop(guard);
        site.withdraw(&phone.device, token(&preview).as_deref())
            .map_err(ctx("withdraw"))?;
        assert!(!admits(&site, &phone, None));
        assert_eq!(
            allowed(&site, &phone)?,
            Outcome::Applied {
                revision: NonZeroU64::new(4).unwrap_or(NonZeroU64::MIN)
            }
        );
        Ok(())
    }

    #[test]
    fn the_preview_names_the_exact_command_and_no_other_right() {
        let outcome = Outcome::Preview {
            confirmation: ContentDigest::of(b"review"),
            revision: NonZeroU64::MIN,
        };
        let shown = text(UiLanguage::English, Access::Allow, "my phone", &outcome);
        assert!(shown.contains("--device 'my phone' --access allow --confirm "));
        assert!(shown.contains("until you revoke it"));
        assert_ne!(
            shown,
            text(UiLanguage::German, Access::Allow, "my phone", &outcome)
        );
    }
}
