//! Durations, permanent approvals and the values shown for a device.

use std::{num::NonZeroU64, path::Path};

use harw_protocol::{
    device_access::{End, MAX_LABEL_CHARS, Term},
    uia::{AssistantCapability, AssistantInstanceKey, is_safe_display_name},
};
use harw_session_host::{HostError, membership::VerifiedUserMembership, uia_grants::UNTIL_REVOKED};
use harw_types::{DeviceId, PermissionTier};
use jiff::Timestamp;

use super::ledger::{Ledger, Permanent};
use crate::personal_uia_grant::{active_device, require_permanent_owner};

pub(super) const HOUR: i64 = 3600;
pub(super) const DAY: i64 = 24 * HOUR;
/// An ended access is offered for renewal only this long.
pub(super) const RENEWABLE_AFTER_END: i64 = 30 * DAY;

/// The one check for access without an end, for reading, sending, delivery and
/// notebooks alike. A timed grant passes, its own checks still apply. A grant
/// until revocation needs an Owner device, or the stored permanent approval of
/// exactly this device, key, assistant, grant revision and current role. A
/// role change therefore suspends the access at once.
///
/// It takes no lock, so it can run inside membership and grant guards.
///
/// # Errors
/// `Revoked` without such an approval, `Storage` when the list is damaged.
pub(crate) fn permanent_access_current(
    remote_dir: &Path,
    member: &VerifiedUserMembership,
    instance: &AssistantInstanceKey,
    revision: NonZeroU64,
    expires_at: Timestamp,
) -> Result<(), HostError> {
    match require_permanent_owner(remote_dir, member, expires_at) {
        Err(HostError::Revoked) => {}
        settled => return settled,
    }
    let role = active_device(remote_dir, member)?.tier;
    let approved = permanent_approved(
        remote_dir,
        &Permanent {
            device: member.device.clone(),
            key_fingerprint: member.key_fingerprint,
            instance: instance.clone(),
            role,
            grant_revision: revision,
        },
    )
    .map_err(|error| match error {
        HostError::Denied(text) => HostError::Storage(text),
        other => other,
    })?;
    if approved {
        Ok(())
    } else {
        Err(HostError::Revoked)
    }
}

/// Whether exactly this permanent approval is stored.
///
/// # Errors
/// Reports an unreadable list.
pub(crate) fn permanent_approved(
    remote_dir: &Path,
    approval: &Permanent,
) -> Result<bool, HostError> {
    Ok(approval.role != PermissionTier::Owner
        && Ledger::new(remote_dir).load()?.permanent.contains(approval))
}

/// Store the permanent approval of the next grant revision. It has no effect
/// until a grant with exactly this revision and no end exists.
///
/// # Errors
/// Reports an unreadable, full or busy list.
pub(crate) fn approve_permanent(remote_dir: &Path, approval: Permanent) -> Result<(), HostError> {
    Ledger::new(remote_dir).update(|book| {
        if !book.permanent.contains(&approval) {
            book.permanent.retain(|entry| {
                entry.device != approval.device
                    || entry.instance != approval.instance
                    || entry.grant_revision != approval.grant_revision
            });
            book.permanent.push(approval);
        }
        Ok(())
    })
}

/// Drop the permanent approvals of this device and assistant, except the one of
/// the grant revision `keep`. Creates no file.
///
/// # Errors
/// Reports an unreadable or busy list.
pub(crate) fn forget_permanent(
    remote_dir: &Path,
    device: &DeviceId,
    instance: &AssistantInstanceKey,
    keep: Option<NonZeroU64>,
) -> Result<(), HostError> {
    let outdated = |entry: &Permanent| {
        entry.device == *device && entry.instance == *instance && Some(entry.grant_revision) != keep
    };
    let ledger = Ledger::new(remote_dir);
    if !ledger.load()?.permanent.iter().any(outdated) {
        return Ok(());
    }
    ledger.update(|book| {
        book.permanent.retain(|entry| !outdated(entry));
        Ok(())
    })
}

/// The stored default duration of a role.
///
/// # Errors
/// Reports an unreadable list.
pub(crate) fn default_term(remote_dir: &Path, role: PermissionTier) -> Result<Term, HostError> {
    Ok(Ledger::new(remote_dir).load()?.default_term(role))
}

/// The one absolute end of an approval, in whole seconds.
pub(super) fn end_at(now: i64, term: Term) -> Result<End, HostError> {
    match term {
        Term::UntilRevoked => Ok(End::UntilRevoked),
        Term::Seconds(seconds) => now
            .checked_add(i64::from(seconds))
            .map(End::At)
            .ok_or_else(|| HostError::Denied("the duration is out of range".into())),
    }
}

/// The end of a stored grant as it is shown and compared.
pub(super) fn end_of(expires_at: Timestamp) -> End {
    if expires_at == UNTIL_REVOKED {
        End::UntilRevoked
    } else {
        End::At(expires_at.as_second())
    }
}

/// How long before its end an access is offered for renewal: a fifth of its
/// original duration, at least one hour and at most three days. An unknown
/// duration counts as a long one.
pub(super) fn renewal_window(original: Option<i64>) -> i64 {
    original.map_or(3 * DAY, |seconds| (seconds / 5).clamp(HOUR, 3 * DAY))
}

/// Whether an access with this end is offered for renewal now.
pub(super) fn renewable(now: i64, end: i64, original: Option<i64>) -> bool {
    end.saturating_sub(now) <= renewal_window(original)
        && now.saturating_sub(end) <= RENEWABLE_AFTER_END
}

/// The remaining time as a duration, or `None` for an ended access or a
/// remainder that is no valid duration.
pub(super) fn remaining(now: i64, end: End) -> Option<Term> {
    let term = match end {
        End::UntilRevoked => Term::UntilRevoked,
        End::At(unix) => Term::Seconds(u32::try_from(unix.checked_sub(now)?).ok()?),
    };
    term.validate().is_ok().then_some(term)
}

/// Rights that need an Owner device with approval permission, and the device
/// management, which is granted only on the gateway's own machine.
pub(super) fn owner_only(capability: AssistantCapability) -> bool {
    matches!(
        capability,
        AssistantCapability::Configure
            | AssistantCapability::ManageLifecycle
            | AssistantCapability::DelegateTasks
            | AssistantCapability::ManageDevices
    )
}

/// The rights in wire order, each once.
pub(super) fn wire_order(permissions: &[AssistantCapability]) -> Vec<AssistantCapability> {
    let mut permissions = permissions.to_vec();
    permissions.sort_unstable_by_key(|capability| *capability as u8);
    permissions.dedup();
    permissions
}

/// The first eight fingerprint bytes for a comparison by eye.
pub(super) fn key_code(fingerprint: &[u8; 32]) -> String {
    use std::fmt::Write as _;

    fingerprint
        .iter()
        .take(8)
        .fold("blake3:".to_owned(), |mut code, byte| {
            // Writing to a string cannot fail.
            let _ = write!(code, "{byte:02x}");
            code
        })
}

/// A label that is safe to show. The stored one is chosen by the device.
pub(super) fn safe_label(label: &str) -> String {
    let visible: String = label
        .chars()
        .filter(|ch| !ch.is_control() && !is_direction_mark(*ch))
        .collect();
    let short: String = visible.trim().chars().take(MAX_LABEL_CHARS).collect();
    let short = short.trim();
    if is_safe_display_name(short) {
        short.to_owned()
    } else {
        "device".to_owned()
    }
}

fn is_direction_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
    )
}
