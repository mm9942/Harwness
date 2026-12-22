//! Local release of the notice inbox for one device. It shows the notices of
//! every device of the owner, so it is separate from the contact controls and
//! off by default.

use super::super::{
    authority,
    inbox::{MAX_SHARES, NoticeShare, Reminders},
    notices::RELEASE,
    readable_term,
};
use super::grant::{Access, confirmed, source};
use super::*;
use crate::personal_uia_grant::Target;
use harw_protocol::uia::AssistantCapability;
use serde_json::{Value, json};

pub(super) fn manage_notices(
    home: &Path,
    target: &Target,
    args: &Args,
) -> Result<Value, HostError> {
    match args.access {
        Access::Restrict | Access::Manage => Err(HostError::Protocol(
            "--notices erfordert --access read oder off.".into(),
        )),
        Access::Off => withdraw(target, args),
        Access::Read => share(home, target, args),
    }
}

/// Withdrawal remains possible when the sender grant is gone.
fn withdraw(target: &Target, args: &Args) -> Result<Value, HostError> {
    target.with_current_work_directory(|dir, record| {
        authority::require_owner(target)?;
        let mut store = Transaction::<Reminders>::begin(dir, &record.instance)?;
        let member = target.member();
        let review = digest(&(
            "harw.personal-uia.notices.revoke/v1",
            owner(record, member)?,
            target.directory_identity()?,
            identity(dir)?,
            record,
            store.data.sharing_revision,
        ))?;
        let applied = confirmed(args, review)?;
        if applied {
            let revision = store.data.next_sharing_revision()?;
            store.data.sharing.retain(|row| row.device != member.device);
            store.data.sharing_revision = revision.get();
            store.save()?;
        }
        Ok(json!({
            "state": if applied { "applied" } else { "preview" },
            "scope": "notices", "access": args.access, "device": member.device,
            "instance": record.instance.instance_id,
            "sharing_revision": store.data.sharing_revision,
            "confirmation": (!applied).then_some(review),
        }))
    })
}

fn share(home: &Path, target: &Target, args: &Args) -> Result<Value, HostError> {
    target.with_current_work_directory_at_live_epoch(|dir, _, record, epoch| {
        let grant = target.current_send_grant()?;
        if !grant.capabilities.contains(&AssistantCapability::Discover) {
            return Err(HostError::Revoked);
        }
        let source = source(home, target, dir, epoch)?;
        let visit = Visit {
            source: &source,
            record,
            member: target.member(),
            revision: grant.revision,
            expires_at: grant.expires_at,
        };
        target.with_current_work_grant(epoch, grant.revision, grant.expires_at, || {
            visit.current()?;
            let mut store = Transaction::<Reminders>::begin(dir, &record.instance)?;
            let revision = store.data.next_sharing_revision()?;
            let binding = visit.binding(RELEASE)?;
            let review = digest(&("harw.personal-uia.notices.grant/v1", binding, revision))?;
            let applied = confirmed(args, review)?;
            if applied {
                let now = Timestamp::now();
                store
                    .data
                    .sharing
                    .retain(|row| row.device != visit.member.device && row.expires_at > now);
                if store.data.sharing.len() >= MAX_SHARES {
                    return Err(HostError::Busy("Zu viele aktive Gerätefreigaben.".into()));
                }
                store.data.sharing.push(NoticeShare {
                    device: visit.member.device.clone(),
                    binding,
                    expires_at: grant.expires_at,
                    revision,
                    epoch: visit.lasting_epoch(),
                });
                store.data.sharing_revision = revision.get();
                store.save_guarded(now, grant.expires_at, || visit.current().is_ok())?;
            }
            let report = json!({
                "state": if applied { "applied" } else { "preview" },
                "scope": "notices", "access": args.access,
                "device": visit.member.device, "instance": record.instance.instance_id,
                "sharing_revision": revision, "grant_revision": grant.revision,
                "expires_at": grant.expires_at, "coordinator_epoch": epoch,
                "disclosure": ["reminders", "research", "published_contacts", "other_notices"],
                "acknowledge": "all_owner_devices", "chat_read_marker": "unchanged",
                "push": false, "model_access": false,
                "confirmation": (!applied).then_some(review),
            });
            Ok(readable_term(report, grant.expires_at))
        })
    })
}
